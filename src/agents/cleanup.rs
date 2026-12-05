//! Aufräumen: alles, was nrzX und seine Agenten auf dem Rechner anlegen, auf einen Blick und
//! mit einem Klick leerbar – Docker (Container, Volumes, Images, Netzwerke), Build-Ordner
//! (`target`, `node_modules` …), Caches, temporäre Dateien, Anhänge, verwaiste Ordner, Modelle.
//!
//! Docker-Dinge erkennt nrzX an der Markierung `nrzx=1` (der `docker`-Ersatz in `shims/` setzt sie
//! bei `run`, `create`, `build`, `volume create`, `network create`) und an Compose-Projekten
//! `nrzx-t<thread>` (`COMPOSE_PROJECT_NAME` in jedem Lauf). Nichts anderes wird angefasst.
//!
//! Routen: `GET /cleanup`, `POST /cleanup` (Administratoren). Für Agenten: MCP-Werkzeug
//! `cleanup` (nur der eigene Thread: `Scope::Thread`).

use crate::auth::AdminUser;
use crate::error::{AppError, AppResult};
use crate::AppState;
use nrzx_shared::agents::{CleanupCategory, CleanupReport, CleanupRequest, CleanupResult};
use rocket::serde::json::Json;
use rocket::{get, post, routes, Route, State};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tokio::process::Command;

pub fn routes() -> Vec<Route> {
    routes![report, run]
}

/// Compose-Projekt eines Threads (auch als Namenspräfix aller seiner Docker-Dinge).
pub fn compose_project(thread_id: i64) -> String {
    format!("nrzx-t{thread_id}")
}

/// Umgebung, die jeder Lauf bekommt: Compose-Projekt und Thread für die Docker-Markierung.
pub fn run_env(thread_id: i64) -> Vec<(String, String)> {
    vec![("COMPOSE_PROJECT_NAME".into(), compose_project(thread_id)), ("NRZX_THREAD".into(), thread_id.to_string())]
}

#[derive(Clone)]
pub enum Scope {
    /// Alles von nrzX (Einstellungen)
    All,
    /// Nur ein Thread: sein Arbeitsordner und seine Docker-Dinge
    Thread(i64, PathBuf),
}

pub const KEYS: [&str; 7] = ["docker", "artifacts", "caches", "tmp", "attachments", "orphans", "models"];

/// Ordnernamen, die ein Build oder Paketmanager erzeugt und die sich neu erzeugen lassen –
/// nur mit der zugehörigen Datei daneben.
const ARTIFACTS: &[(&str, &[&str])] = &[
    ("target", &["Cargo.toml"]),
    ("node_modules", &["package.json"]),
    (".next", &["package.json"]),
    (".nuxt", &["package.json"]),
    (".svelte-kit", &["package.json"]),
    (".turbo", &["package.json"]),
    (".parcel-cache", &["package.json"]),
    ("dist", &["Dioxus.toml", "package.json", "Cargo.toml"]),
    (".venv", &["pyproject.toml", "requirements.txt"]),
    ("__pycache__", &[]),
    (".pytest_cache", &[]),
    (".gradle", &["build.gradle", "build.gradle.kts"]),
    ("Pods", &["Podfile"]),
];

/// Caches in den Homes der Agent-Konten (relativ zu `accounts/<id>/home`).
const HOME_CACHES: &[&str] = &[".cache", ".npm/_cacache", ".npm/_logs", ".bun/install/cache", ".cargo/registry/cache", ".cargo/registry/src", "Library/Caches"];

// ------------------------------------------------------------------ Größen

fn dir_size(p: &Path) -> u64 {
    let Ok(md) = std::fs::symlink_metadata(p) else { return 0 };
    if md.is_file() || md.file_type().is_symlink() {
        return md.len();
    }
    let Ok(rd) = std::fs::read_dir(p) else { return 0 };
    rd.flatten().map(|e| dir_size(&e.path())).sum()
}

fn remove(p: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(p) {
        Ok(md) if md.is_dir() => std::fs::remove_dir_all(p),
        Ok(_) => std::fs::remove_file(p),
        Err(_) => Ok(()),
    }
}

fn children(p: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(p).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default()
}

/// Build-Ordner unter `root` (höchstens 5 Ebenen tief; in gefundene wird nicht weiter hinein gesucht).
fn find_artifacts(root: &Path, depth: u8, out: &mut Vec<PathBuf>) {
    if depth > 5 {
        return;
    }
    for p in children(root) {
        let Ok(md) = std::fs::symlink_metadata(&p) else { continue };
        if !md.is_dir() {
            continue;
        }
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == ".git" {
            continue;
        }
        if let Some((_, markers)) = ARTIFACTS.iter().find(|(n, _)| *n == name) {
            let parent = p.parent().unwrap_or(root);
            if markers.is_empty() || markers.iter().any(|m| parent.join(m).exists()) {
                out.push(p);
                continue;
            }
        }
        find_artifacts(&p, depth + 1, out);
    }
}

/// Ordner, in denen Agenten arbeiten.
fn work_roots(state: &AppState, scope: &Scope) -> Vec<PathBuf> {
    match scope {
        Scope::Thread(_, dir) => vec![dir.clone()],
        Scope::All => {
            let c = &state.config;
            let mut v = Vec::new();
            for ws in children(&c.workspaces_dir()) {
                v.push(ws.join("repo"));
                v.extend(children(&ws.join("worktrees")));
            }
            v.extend(children(&c.scratch_dir()));
            v.extend(children(&c.data_dir.join("bots")));
            v
        }
    }
}

fn artifacts(state: &AppState, scope: &Scope) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for r in work_roots(state, scope) {
        find_artifacts(&r, 0, &mut out);
    }
    out
}

fn caches(state: &AppState) -> Vec<PathBuf> {
    let mut v = Vec::new();
    for acc in children(&state.config.accounts_dir()) {
        for c in HOME_CACHES {
            let p = acc.join("home").join(c);
            if p.exists() {
                v.push(p);
            }
        }
    }
    let npm = state.config.tools_dir().join("npm").join("_cacache");
    if npm.exists() {
        v.push(npm);
    }
    v
}

async fn orphans(state: &AppState) -> Vec<PathBuf> {
    let ids = |sql: &'static str| {
        let db = state.db.clone();
        async move { sqlx::query_scalar::<_, i64>(sql).fetch_all(&db).await.unwrap_or_default().into_iter().map(|i| i.to_string()).collect::<HashSet<_>>() }
    };
    let (projects, threads) = (ids("SELECT id FROM projects").await, ids("SELECT id FROM threads").await);
    let name = |p: &Path| p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
    let mut v = Vec::new();
    for ws in children(&state.config.workspaces_dir()) {
        if !projects.contains(&name(&ws)) {
            v.push(ws);
            continue;
        }
        v.extend(children(&ws.join("worktrees")).into_iter().filter(|w| !threads.contains(&name(w))));
    }
    v.extend(children(&state.config.scratch_dir()).into_iter().filter(|s| !threads.contains(&name(s))));
    v
}

/// Temporäres, das seit über einer Stunde nicht angefasst wurde (laufende Läufe bleiben heil).
fn tmp_entries(state: &AppState) -> Vec<PathBuf> {
    let old = |p: &PathBuf| {
        std::fs::symlink_metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|e| e.as_secs() > 3600)
    };
    let mut v = Vec::new();
    for top in children(&state.config.tmp_dir()) {
        if top.is_dir() {
            v.extend(children(&top).into_iter().filter(old));
        } else if old(&top) {
            v.push(top);
        }
    }
    v
}

// ------------------------------------------------------------------ Docker

#[derive(Default)]
struct DockerItems {
    /// (Art, ID, Anzeigename)
    items: Vec<(&'static str, String, String)>,
    bytes: u64,
}

async fn docker_bin(state: &AppState) -> Option<PathBuf> {
    super::tools::find(state, super::tools::DOCKER, &["docker"]).map(|(p, _)| p)
}

async fn docker_out(bin: &Path, args: &[&str]) -> Option<String> {
    let out = tokio::time::timeout(std::time::Duration::from_secs(20), Command::new(bin).args(args).output()).await.ok()?.ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Gehört das zu nrzX (und im Thread-Bereich zu diesem Thread)?
fn mine(labels: &str, name: &str, scope: &Scope) -> bool {
    let has = |k: &str, v: &str| labels.split(',').any(|l| l.trim() == format!("{k}={v}"));
    let project = labels.split(',').find_map(|l| l.trim().strip_prefix("com.docker.compose.project=")).unwrap_or("");
    match scope {
        Scope::All => has("nrzx", "1") || project.starts_with("nrzx-") || name.starts_with("nrzx-"),
        Scope::Thread(id, _) => {
            let p = compose_project(*id);
            has("nrzx.thread", &id.to_string()) || project == p || name.starts_with(&format!("{p}-")) || name.starts_with(&format!("{p}_"))
        }
    }
}

async fn docker_items(state: &AppState, scope: &Scope) -> DockerItems {
    let mut d = DockerItems::default();
    let Some(bin) = docker_bin(state).await else { return d };
    let list = |text: Option<String>| text.unwrap_or_default().lines().map(|l| l.split('\t').map(str::to_string).collect::<Vec<_>>()).collect::<Vec<_>>();
    for f in list(docker_out(&bin, &["ps", "-a", "--format", "{{.ID}}\t{{.Names}}\t{{.Labels}}"]).await) {
        if f.len() == 3 && mine(&f[2], &f[1], scope) {
            d.items.push(("container", f[0].clone(), f[1].clone()));
        }
    }
    for f in list(docker_out(&bin, &["volume", "ls", "--format", "{{.Name}}\t{{.Labels}}"]).await) {
        if f.len() == 2 && mine(&f[1], &f[0], scope) {
            d.items.push(("volume", f[0].clone(), f[0].clone()));
        }
    }
    for f in list(docker_out(&bin, &["network", "ls", "--format", "{{.ID}}\t{{.Name}}\t{{.Labels}}"]).await) {
        if f.len() == 3 && mine(&f[2], &f[1], scope) {
            d.items.push(("network", f[0].clone(), f[1].clone()));
        }
    }
    for f in list(docker_out(&bin, &["image", "ls", "--format", "{{.ID}}\t{{.Repository}}:{{.Tag}}\t{{.Size}}"]).await) {
        if f.len() == 3 && (mine("", &f[1], scope) && f[1].starts_with("nrzx-")) {
            d.bytes += parse_size(&f[2]);
            d.items.push(("image", f[0].clone(), f[1].clone()));
        }
    }
    // Images mit Markierung (`docker build --label nrzx=1`)
    let filter = match scope {
        Scope::All => "label=nrzx=1".to_string(),
        Scope::Thread(id, _) => format!("label=nrzx.thread={id}"),
    };
    for f in list(docker_out(&bin, &["image", "ls", "--filter", &filter, "--format", "{{.ID}}\t{{.Repository}}:{{.Tag}}\t{{.Size}}"]).await) {
        if f.len() == 3 && !d.items.iter().any(|i| i.0 == "image" && i.1 == f[0]) {
            d.bytes += parse_size(&f[2]);
            d.items.push(("image", f[0].clone(), f[1].clone()));
        }
    }
    // Volumes: Größe aus `docker system df -v` (nur Gesamtübersicht, grob)
    let vols: HashSet<&str> = d.items.iter().filter(|i| i.0 == "volume").map(|i| i.1.as_str()).collect();
    if !vols.is_empty() {
        let out = docker_out(&bin, &["system", "df", "-v", "--format", "{{json .Volumes}}"]).await.unwrap_or_default();
        if let Ok(v) = serde_json::from_str::<Vec<serde_json::Value>>(out.trim()) {
            for x in v {
                if x["Name"].as_str().is_some_and(|n| vols.contains(n)) {
                    d.bytes += parse_size(x["Size"].as_str().unwrap_or(""));
                }
            }
        }
    }
    d
}

/// "1.2GB", "340kB", "0B" → Bytes.
fn parse_size(s: &str) -> u64 {
    let s = s.trim();
    let n: String = s.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let unit = s[n.len()..].trim().to_ascii_lowercase();
    let mul = match unit.as_str() {
        "kb" | "kib" => 1e3,
        "mb" | "mib" => 1e6,
        "gb" | "gib" => 1e9,
        "tb" | "tib" => 1e12,
        _ => 1.0,
    };
    (n.parse::<f64>().unwrap_or(0.0) * mul) as u64
}

async fn docker_remove(state: &AppState, scope: &Scope, errors: &mut Vec<String>) -> u64 {
    let Some(bin) = docker_bin(state).await else { return 0 };
    let d = docker_items(state, scope).await;
    // Reihenfolge: Container zuerst (halten Volumes, Netzwerke und Images fest)
    for kind in ["container", "network", "volume", "image"] {
        let ids: Vec<&str> = d.items.iter().filter(|i| i.0 == kind).map(|i| i.1.as_str()).collect();
        if ids.is_empty() {
            continue;
        }
        let mut args: Vec<&str> = match kind {
            "container" => vec!["rm", "-f", "-v"],
            "network" => vec!["network", "rm"],
            "volume" => vec!["volume", "rm", "-f"],
            _ => vec!["image", "rm", "-f"],
        };
        args.extend(ids);
        let out = tokio::time::timeout(std::time::Duration::from_secs(120), Command::new(&bin).args(&args).output()).await;
        match out {
            Ok(Ok(o)) if !o.status.success() => errors.push(format!("docker {kind}: {}", String::from_utf8_lossy(&o.stderr).trim())),
            Ok(Err(e)) => errors.push(format!("docker {kind}: {e}")),
            Err(_) => errors.push(format!("docker {kind}: Zeitüberschreitung")),
            _ => {}
        }
    }
    d.bytes
}

// ------------------------------------------------------------------ Bericht und Aufräumen

fn cat(key: &str, label: &str, description: &str, paths: &[PathBuf]) -> CleanupCategory {
    CleanupCategory {
        key: key.into(),
        label: label.into(),
        description: description.into(),
        bytes: paths.iter().map(|p| dir_size(p)).sum(),
        count: paths.len() as u64,
        items: paths.iter().take(8).map(|p| p.to_string_lossy().into_owned()).collect(),
    }
}

/// Bericht über das Aufräumbare im Bereich `scope`.
pub async fn scan(state: &AppState, scope: &Scope) -> CleanupReport {
    let d = docker_items(state, scope).await;
    let docker_available = docker_bin(state).await.is_some();
    let docker = CleanupCategory {
        key: "docker".into(),
        label: "Docker".into(),
        description: "Container, Volumes, Netzwerke und Images, die Agenten angelegt haben".into(),
        bytes: d.bytes,
        count: d.items.len() as u64,
        items: d.items.iter().take(8).map(|(k, _, n)| format!("{k}: {n}")).collect(),
    };
    let (st, sc) = (state.clone(), scope.clone());
    let art = tokio::task::spawn_blocking(move || {
        let a = artifacts(&st, &sc);
        cat("artifacts", "Build-Ordner", "target, node_modules, dist, .venv … in Arbeitsordnern – werden beim nächsten Build neu erzeugt", &a)
    })
    .await
    .unwrap_or_default();
    let mut categories = vec![docker, art];
    if matches!(scope, Scope::All) {
        let st = state.clone();
        let orph = orphans(state).await;
        let rest = tokio::task::spawn_blocking(move || {
            let c = &st.config;
            vec![
                cat("caches", "Caches", "Paket- und Build-Caches in den Konto-Homes der Agenten", &caches(&st)),
                cat("tmp", "Temporäre Dateien", "Zwischenablagen von Läufen und Importen (älter als eine Stunde)", &tmp_entries(&st)),
                cat("attachments", "Anhänge", "Im Composer angehängte Dateien (Bilder) – bestehende Chats zeigen sie dann nicht mehr", &children(&c.attachments_dir())),
                cat("orphans", "Verwaiste Ordner", "Arbeitsordner von Projekten und Threads, die es nicht mehr gibt", &orph),
                cat("models", "Sprachmodelle", "Whisper-Modelle für die Sprachsteuerung – werden bei Bedarf neu geladen", &children(&c.models_dir())),
            ]
        })
        .await
        .unwrap_or_default();
        categories.extend(rest);
    }
    CleanupReport { categories, docker_available }
}

/// Die gewählten Gruppen leeren. Gibt (freigegebene Bytes, Fehler) zurück.
pub async fn clean(state: &AppState, scope: &Scope, keys: &[String]) -> (u64, Vec<String>) {
    let mut errors = Vec::new();
    let mut freed = 0u64;
    for key in keys {
        let key = key.as_str();
        if matches!(scope, Scope::Thread(..)) && !matches!(key, "docker" | "artifacts") {
            errors.push(format!("{key}: nicht für einzelne Threads"));
            continue;
        }
        if key == "docker" {
            freed += docker_remove(state, scope, &mut errors).await;
            continue;
        }
        let paths = match key {
            "artifacts" => {
                let (st, sc) = (state.clone(), scope.clone());
                tokio::task::spawn_blocking(move || artifacts(&st, &sc)).await.unwrap_or_default()
            }
            "caches" => caches(state),
            "tmp" => tmp_entries(state),
            "attachments" => children(&state.config.attachments_dir()),
            "orphans" => orphans(state).await,
            "models" => children(&state.config.models_dir()),
            other => {
                errors.push(format!("Unbekannt: {other}"));
                continue;
            }
        };
        let r = tokio::task::spawn_blocking(move || {
            let mut freed = 0;
            let mut errs = Vec::new();
            for p in paths {
                let size = dir_size(&p);
                match remove(&p) {
                    Ok(()) => freed += size,
                    Err(e) => errs.push(format!("{}: {e}", p.display())),
                }
            }
            (freed, errs)
        })
        .await
        .unwrap_or_default();
        freed += r.0;
        errors.extend(r.1);
    }
    (freed, errors)
}

/// `GET /cleanup`
#[get("/cleanup")]
async fn report(state: &State<AppState>, _admin: AdminUser) -> Json<CleanupReport> {
    Json(scan(state, &Scope::All).await)
}

/// `POST /cleanup` – gewählte Gruppen leeren.
#[post("/cleanup", data = "<body>")]
async fn run(state: &State<AppState>, _admin: AdminUser, body: Json<CleanupRequest>) -> AppResult<Json<CleanupResult>> {
    if body.keys.iter().any(|k| !KEYS.contains(&k.as_str())) {
        return Err(AppError::bad("Unbekannte Gruppe"));
    }
    let (freed_bytes, errors) = clean(state, &Scope::All, &body.keys).await;
    Ok(Json(CleanupResult { freed_bytes, errors, report: scan(state, &Scope::All).await }))
}

/// Antwort für das MCP-Werkzeug `cleanup`.
pub async fn tool_call(state: &AppState, thread_id: i64, workdir: PathBuf, args: &serde_json::Value) -> AppResult<serde_json::Value> {
    let scope = Scope::Thread(thread_id, workdir);
    let human = |b: u64| format!("{:.1} MB", b as f64 / 1e6);
    if args["action"].as_str() == Some("clean") {
        let targets: Vec<String> = args["targets"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_else(|| vec!["docker".into(), "artifacts".into()]);
        let (freed, errors) = clean(state, &scope, &targets).await;
        return Ok(serde_json::json!({"freed": human(freed), "errors": errors}));
    }
    let r = scan(state, &scope).await;
    Ok(serde_json::json!({
        "dockerAvailable": r.docker_available,
        "found": r.categories.iter().map(|c| serde_json::json!({"target": c.key, "count": c.count, "size": human(c.bytes), "examples": c.items})).collect::<Vec<_>>(),
        "next": "Call with action \"clean\" and targets [\"docker\", \"artifacts\"] to remove them."
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("1.5GB"), 1_500_000_000);
        assert_eq!(parse_size("340kB"), 340_000);
        assert_eq!(parse_size("0B"), 0);
    }

    #[test]
    fn ownership() {
        assert!(mine("nrzx=1,a=b", "x", &Scope::All));
        assert!(mine("com.docker.compose.project=nrzx-t4", "db", &Scope::All));
        assert!(!mine("a=b", "postgres", &Scope::All));
        let t = Scope::Thread(4, PathBuf::new());
        assert!(mine("com.docker.compose.project=nrzx-t4", "x", &t));
        assert!(!mine("com.docker.compose.project=nrzx-t45", "x", &t));
        assert!(!mine("nrzx=1", "other", &t));
        assert!(mine("nrzx.thread=4", "other", &t));
    }

    #[test]
    fn artifacts_need_marker() {
        let d = std::env::temp_dir().join(format!("nrzx-art-{}", std::process::id()));
        std::fs::create_dir_all(d.join("a/target")).unwrap();
        std::fs::create_dir_all(d.join("b/target")).unwrap();
        std::fs::write(d.join("a/Cargo.toml"), "").unwrap();
        let mut out = Vec::new();
        find_artifacts(&d, 0, &mut out);
        assert_eq!(out, vec![d.join("a/target")]);
        std::fs::remove_dir_all(&d).ok();
    }
}
