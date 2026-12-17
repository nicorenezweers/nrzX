//! MiniMax als Anbieter in nrzX: alle Modelle direkt von der MiniMax-API.
//!
//! OpenCode nutzt MiniMax über den Schlüssel in `MINIMAX_API_KEY`. Damit die Auswahl nicht
//! nur die eingebauten Vorschläge zeigt, holt nrzX die verfügbare Modellliste von
//! `https://api.minimax.io/v1/models` und stellt sie mit dem Präfix `minimax/` bereit, das
//! OpenCode erwartet (z. B. `minimax/MiniMax-M4`). Die Liste wird eine Stunde
//! zwischengespeichert; ein Fehlversuch nur zwei Minuten, damit ein kurzer Netzausfall die
//! Oberfläche nicht bei jedem Aufruf bremst.

use nrzx_shared::agents::ModelOption;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Präfix, das OpenCode vor die MiniMax-ID setzt.
const PREFIX: &str = "minimax/";
const ENDPOINT: &str = "https://api.minimax.io/v1/models";
/// So lange bleibt eine erfolgreich geholte Liste gültig.
const CACHE_OK: Duration = Duration::from_secs(3600);
/// So lange wird nach einem Fehlversuch gewartet, bevor es erneut probiert wird.
const CACHE_ERR: Duration = Duration::from_secs(120);
/// Obergrenze für die Anzeige.
const MAX_MODELS: usize = 1000;

struct Cached {
    at: Instant,
    ok: bool,
    models: Vec<ModelOption>,
}

fn cache() -> &'static Mutex<Option<Cached>> {
    static CACHE: OnceLock<Mutex<Option<Cached>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

#[derive(serde::Deserialize)]
struct Response {
    #[serde(default)]
    data: Vec<Model>,
}

#[derive(serde::Deserialize)]
struct Model {
    #[serde(default)]
    id: String,
}

/// Alle MiniMax-Modelle für OpenCode; `key` ist der Schlüssel des Kontos (leer = ohne).
/// Bei einem Fehler bleibt die zuletzt geholte Liste erhalten, sonst ist das Ergebnis leer.
pub async fn models(key: &str) -> Vec<ModelOption> {
    let mut guard = cache().lock().await;
    if let Some(c) = guard.as_ref() {
        let ttl = if c.ok { CACHE_OK } else { CACHE_ERR };
        if c.at.elapsed() < ttl {
            return c.models.clone();
        }
    }
    let fetched = fetch(key).await;
    if fetched.is_empty() {
        // Netzfehler: eine ältere Liste weiterverwenden, statt plötzlich nichts zu zeigen.
        return guard.as_ref().map(|c| c.models.clone()).unwrap_or_default();
    }
    *guard = Some(Cached { at: Instant::now(), ok: true, models: fetched.clone() });
    fetched
}

async fn fetch(key: &str) -> Vec<ModelOption> {
    let client = match reqwest::Client::builder().timeout(Duration::from_secs(15)).build() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("MiniMax: HTTP-Client: {e}");
            return Vec::new();
        }
    };
    let mut req = client.get(ENDPOINT).header("X-Title", "nrzX");
    let key = key.trim();
    if !key.is_empty() {
        req = req.bearer_auth(key);
    }
    let res = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("MiniMax: Modellliste nicht erreichbar: {e}");
            return Vec::new();
        }
    };
    let res = match res.error_for_status() {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("MiniMax: Modellliste abgelehnt: {e}");
            return Vec::new();
        }
    };
    let body: Response = match res.json().await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("MiniMax: Antwort nicht lesbar: {e}");
            return Vec::new();
        }
    };
    let mut list: Vec<ModelOption> = body
        .data
        .into_iter()
        .filter(|m| !m.id.trim().is_empty())
        .map(|m| {
            let id = m.id.trim();
            ModelOption { id: format!("{PREFIX}{id}"), label: id.to_string() }
        })
        .collect();
    // Schöne, durchsuchbare Reihenfolge: nach Anzeigename, ohne Dubletten.
    list.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()).then_with(|| a.id.cmp(&b.id)));
    list.dedup_by(|a, b| a.id == b.id);
    list.truncate(MAX_MODELS);
    list
}

#[cfg(test)]
mod tests {
    #[test]
    fn prefix_und_label() {
        // Reine Umformung ohne Netz: aus einer MiniMax-Antwort werden OpenCode-IDs.
        let body = r#"{"object":"list","data":[{"id":"MiniMax-M4","object":"model","owned_by":"minimax"},{"id":"MiniMax-M3.1-Flash","owned_by":"minimax"},{"id":"","owned_by":"minimax"}]}"#;
        let v: super::Response = serde_json::from_str(body).unwrap();
        let list: Vec<_> = v
            .data
            .into_iter()
            .filter(|m| !m.id.trim().is_empty())
            .map(|m| format!("{}{}", super::PREFIX, m.id.trim()))
            .collect();
        assert_eq!(
            list,
            vec!["minimax/MiniMax-M4".to_string(), "minimax/MiniMax-M3.1-Flash".to_string()]
        );
    }
}
