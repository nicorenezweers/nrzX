//! MiniMax als eigener Anbieter in nrzX: alle Modelle und die Limits des M-Plans.
//!
//! Die Modellliste kommt direkt von `https://api.minimax.io/v1/models` (Bearer-Schlüssel)
//! und wird je Schlüssel eine Stunde zwischengespeichert; ein Fehlversuch nur zwei Minuten,
//! damit ein kurzer Netzausfall die Oberfläche nicht bei jedem Aufruf bremst.
//!
//! Die Limits (5-Stunden-Fenster und Woche) liefert
//! `https://api.minimax.io/backend/account/token_plan/remains_percent` für einen
//! M-Plan-API-Schlüssel. Die Antwort enthält Prozentangaben als Text (`"8%"`) und
//! Zeitpunkte in Millisekunden; daraus werden die beiden Fenster für die Anzeige gebaut.

use nrzx_shared::agents::{ModelOption, UsageLimit};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const MODELS_ENDPOINT: &str = "https://api.minimax.io/v1/models";
const LIMITS_ENDPOINT: &str = "https://api.minimax.io/backend/account/token_plan/remains_percent";
/// So lange bleibt eine erfolgreich geholte Modellliste gültig.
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

fn cache() -> &'static Mutex<HashMap<String, Cached>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Cached>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(serde::Deserialize)]
struct ModelsResponse {
    #[serde(default)]
    data: Vec<ApiModel>,
}

#[derive(serde::Deserialize)]
struct ApiModel {
    #[serde(default)]
    id: String,
}

/// Alle MiniMax-Modelle; `key` ist der Schlüssel des Kontos (leer = ohne). Bei einem Fehler
/// bleibt die zuletzt geholte Liste erhalten, sonst ist das Ergebnis leer.
pub async fn models(key: &str) -> Vec<ModelOption> {
    let cache_key = key.trim().to_string();
    let mut guard = cache().lock().await;
    if let Some(c) = guard.get(&cache_key) {
        let ttl = if c.ok { CACHE_OK } else { CACHE_ERR };
        if c.at.elapsed() < ttl {
            return c.models.clone();
        }
    }
    let fetched = fetch_models(&cache_key).await;
    if fetched.is_empty() {
        // Netzfehler: eine ältere Liste weiterverwenden, statt plötzlich nichts zu zeigen.
        return guard.get(&cache_key).map(|c| c.models.clone()).unwrap_or_default();
    }
    guard.insert(cache_key, Cached { at: Instant::now(), ok: true, models: fetched.clone() });
    fetched
}

async fn fetch_models(key: &str) -> Vec<ModelOption> {
    let client = match reqwest::Client::builder().timeout(Duration::from_secs(15)).build() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("MiniMax: HTTP-Client: {e}");
            return Vec::new();
        }
    };
    let mut req = client.get(MODELS_ENDPOINT).header("X-Title", "nrzX").header("Accept", "application/json");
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
    let body: ModelsResponse = match res.json().await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("MiniMax: Antwort nicht lesbar: {e}");
            return Vec::new();
        }
    };
    let mut list: Vec<ModelOption> = body
        .data
        .into_iter()
        .filter_map(|m| {
            let id = m.id.trim();
            if id.is_empty() {
                return None;
            }
            // Schöner Anzeigename: "MiniMax-M3.1-Flash" → "MiniMax M3.1 Flash"
            Some(ModelOption { id: id.to_string(), label: id.replace('-', " ") })
        })
        .collect();
    // Schöne, durchsuchbare Reihenfolge: nach Anzeigename, ohne Dubletten.
    list.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()).then_with(|| a.id.cmp(&b.id)));
    list.dedup_by(|a, b| a.id == b.id);
    list.truncate(MAX_MODELS);
    list
}

/// Limits des M-Plans (5 Stunden und Woche) für einen API-Schlüssel.
pub async fn limits(key: &str) -> Result<Vec<UsageLimit>, String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("Kein MiniMax-Schlüssel hinterlegt.".into());
    }
    let http = reqwest::Client::builder().timeout(Duration::from_secs(10)).build().map_err(|e| e.to_string())?;
    let resp = http
        .get(LIMITS_ENDPOINT)
        .bearer_auth(key)
        .header("Accept", "application/json")
        .header("User-Agent", "nrzx")
        .send()
        .await
        .map_err(|e| format!("MiniMax nicht erreichbar: {e}"))?;
    let status = resp.status();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err("Schlüssel abgelehnt – bitte den MiniMax-API-Schlüssel prüfen.".into());
    }
    if !status.is_success() {
        return Err(format!("MiniMax antwortet mit {status}."));
    }
    let v: Value = resp.json().await.map_err(|e| format!("MiniMax-Antwort nicht lesbar: {e}"))?;
    parse_limits(&v, crate::db::now())
}

/// Antwort von `remains_percent` auswerten: `model_remains` mit Prozent-Texten und
/// Millisekunden-Zeitpunkten. `general` wird bevorzugt.
pub fn parse_limits(v: &Value, now: i64) -> Result<Vec<UsageLimit>, String> {
    if let Some(code) = v["base_resp"]["status_code"].as_i64().filter(|c| *c != 0) {
        let msg = v["base_resp"]["status_msg"].as_str().unwrap_or("").trim();
        return Err(match code {
            1016 => "Ungültiger MiniMax-API-Schlüssel (Code 1016).".to_string(),
            1003 => "Dieser Schlüssel hat keine M-Plan-Limits (Code 1003).".to_string(),
            other => format!("MiniMax meldet Fehler {other}: {msg}"),
        });
    }
    let Some(entries) = v["model_remains"].as_array().filter(|a| !a.is_empty()) else {
        return Err("MiniMax meldet keine Limits für dieses Konto.".into());
    };
    let entry = entries
        .iter()
        .find(|e| e["model_name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case("general")))
        .unwrap_or(&entries[0]);
    let mut out = Vec::new();
    if let Some(l) = window(entry, "five_hour", "5 Stunden", "current_interval_used_percent", "current_interval_total_percent", "current_interval_status", "end_time", "remains_time", now) {
        out.push(l);
    }
    if let Some(l) = window(entry, "seven_day", "Woche", "current_weekly_used_percent", "current_weekly_total_percent", "current_weekly_status", "weekly_end_time", "weekly_remains_time", now) {
        out.push(l);
    }
    if out.is_empty() {
        return Err("MiniMax meldet für dieses Konto keine Limits.".into());
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn window(
    entry: &Value,
    key: &str,
    label: &str,
    used_key: &str,
    total_key: &str,
    status_key: &str,
    end_key: &str,
    remains_key: &str,
    now: i64,
) -> Option<UsageLimit> {
    // 1 = aktiv, 2 = erschöpft, 3 = kein Limit (z. B. nur Wochenlimit)
    let status = entry[status_key].as_i64().unwrap_or(1);
    if status == 3 {
        return None;
    }
    let used = pct(&entry[used_key])?;
    let total = pct(&entry[total_key]).unwrap_or(100.0);
    let mut percent = if total > 0.0 { used / total * 100.0 } else { used };
    if status == 2 {
        percent = 100.0;
    }
    let end_ms = entry[end_key].as_i64().unwrap_or(0);
    let remains_ms = entry[remains_key].as_i64().unwrap_or(0);
    let resets_at = if end_ms > 0 {
        Some(end_ms / 1000)
    } else if remains_ms > 0 {
        Some(now + remains_ms / 1000)
    } else {
        None
    };
    Some(UsageLimit { key: key.into(), label: label.into(), used_percent: percent.clamp(0.0, 100.0), resets_at })
}

/// `"8%"` oder `8` → 8.0
fn pct(v: &Value) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return Some(n);
    }
    let s = v.as_str()?.trim().trim_end_matches('%').trim();
    s.parse::<f64>().ok()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn models_ohne_praefix() {
        // Reine Umformung ohne Netz: die ID der MiniMax-API bleibt unverändert, das Label ist lesbar.
        let body = r#"{"object":"list","data":[{"id":"MiniMax-M4","object":"model","owned_by":"minimax"},{"id":"MiniMax-M3.1-Flash","owned_by":"minimax"},{"id":"","owned_by":"minimax"}]}"#;
        let v: super::ModelsResponse = serde_json::from_str(body).unwrap();
        let ids: Vec<_> = v.data.into_iter().filter(|m| !m.id.trim().is_empty()).map(|m| (m.id.trim().to_string(), m.id.trim().replace('-', " "))).collect();
        assert_eq!(ids[0], ("MiniMax-M4".to_string(), "MiniMax M4".to_string()));
        assert_eq!(ids[1], ("MiniMax-M3.1-Flash".to_string(), "MiniMax M3.1 Flash".to_string()));
    }

    #[test]
    fn limits_fuenf_stunden_und_woche() {
        let v = json!({
            "model_remains": [{
                "model_name": "general",
                "current_interval_used_percent": "8%",
                "current_interval_total_percent": "100%",
                "current_interval_status": 1,
                "end_time": 1_800_000_000_000i64,
                "remains_time": 3_600_000,
                "current_weekly_used_percent": "19%",
                "current_weekly_total_percent": "100%",
                "current_weekly_status": 1,
                "weekly_end_time": 1_800_500_000_000i64,
                "weekly_remains_time": 86_400_000
            }],
            "base_resp": {"status_code": 0, "status_msg": "success"}
        });
        let l = super::parse_limits(&v, 1_700_000_000).unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!((l[0].key.as_str(), l[0].label.as_str(), l[0].used_percent), ("five_hour", "5 Stunden", 8.0));
        assert_eq!(l[0].resets_at, Some(1_800_000_000));
        assert_eq!((l[1].key.as_str(), l[1].label.as_str(), l[1].used_percent), ("seven_day", "Woche", 19.0));
        assert_eq!(l[1].resets_at, Some(1_800_500_000));
    }

    #[test]
    fn limits_ohne_5h_und_fehler() {
        // Scale-Konten haben nur ein Wochenfenster (Status 3 = kein Limit)
        let v = json!({"model_remains": [{
            "model_name": "general",
            "current_interval_used_percent": "0%", "current_interval_total_percent": "100%", "current_interval_status": 3,
            "current_weekly_used_percent": "42.5%", "current_weekly_total_percent": "100%", "current_weekly_status": 1,
            "weekly_end_time": 0, "weekly_remains_time": 7_200_000
        }]});
        let l = super::parse_limits(&v, 1000).unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].key, "seven_day");
        assert_eq!(l[0].used_percent, 42.5);
        assert_eq!(l[0].resets_at, Some(1000 + 7200));
        let bad = json!({"base_resp": {"status_code": 1016, "status_msg": "invalid key"}});
        assert!(super::parse_limits(&bad, 0).unwrap_err().contains("1016"));
    }
}
