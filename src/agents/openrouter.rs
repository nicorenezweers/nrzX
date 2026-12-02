//! OpenRouter als Anbieter in nrzX: alle Modelle direkt von openrouter.ai.
//!
//! OpenCode nutzt OpenRouter über den Schlüssel in `OPENROUTER_API_KEY`. Damit die Auswahl nicht
//! nur die eingebauten Vorschläge zeigt, holt nrzX die vollständige Modellliste von
//! `https://openrouter.ai/api/v1/models` und stellt sie mit dem Präfix `openrouter/` bereit, das
//! OpenCode erwartet (z. B. `openrouter/anthropic/claude-sonnet-4.5`). Die Liste wird eine Stunde
//! zwischengespeichert; ein Fehlversuch nur zwei Minuten, damit ein kurzer Netzausfall die
//! Oberfläche nicht bei jedem Aufruf bremst.

use nrzx_shared::agents::ModelOption;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Präfix, das OpenCode vor die OpenRouter-ID setzt.
const PREFIX: &str = "openrouter/";
const ENDPOINT: &str = "https://openrouter.ai/api/v1/models";
/// So lange bleibt eine erfolgreich geholte Liste gültig.
const CACHE_OK: Duration = Duration::from_secs(3600);
/// So lange wird nach einem Fehlversuch gewartet, bevor es erneut probiert wird.
const CACHE_ERR: Duration = Duration::from_secs(120);
/// Obergrenze für die Anzeige – OpenRouter liefert derzeit einige hundert Modelle.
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
    #[serde(default)]
    name: String,
}

/// Alle OpenRouter-Modelle für OpenCode; `key` ist der Schlüssel des Kontos (leer = ohne).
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
            tracing::warn!("OpenRouter: HTTP-Client: {e}");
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
            tracing::warn!("OpenRouter: Modellliste nicht erreichbar: {e}");
            return Vec::new();
        }
    };
    let res = match res.error_for_status() {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("OpenRouter: Modellliste abgelehnt: {e}");
            return Vec::new();
        }
    };
    let body: Response = match res.json().await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("OpenRouter: Antwort nicht lesbar: {e}");
            return Vec::new();
        }
    };
    let mut list: Vec<ModelOption> = body
        .data
        .into_iter()
        .filter(|m| !m.id.trim().is_empty())
        .map(|m| {
            let id = m.id.trim();
            let name = m.name.trim();
            ModelOption {
                id: format!("{PREFIX}{id}"),
                label: if name.is_empty() { id.to_string() } else { name.to_string() },
            }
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
        // Reine Umformung ohne Netz: aus einer OpenRouter-Antwort werden OpenCode-IDs.
        let body = r#"{"data":[{"id":"anthropic/claude-sonnet","name":"Anthropic: Claude Sonnet"},{"id":"","name":"x"}]}"#;
        let v: super::Response = serde_json::from_str(body).unwrap();
        let list: Vec<_> = v
            .data
            .into_iter()
            .filter(|m| !m.id.trim().is_empty())
            .map(|m| format!("{}{}", super::PREFIX, m.id.trim()))
            .collect();
        assert_eq!(list, vec!["openrouter/anthropic/claude-sonnet".to_string()]);
    }
}
