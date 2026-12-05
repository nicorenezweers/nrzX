//! Einstellungen → Speicher: alles, was nrzX und die Agenten angelegt haben (Docker, Build-Ordner,
//! Caches …) mit Größe, einzeln oder alles auf einmal leerbar.

use crate::api;
use crate::components::common::*;
use crate::components::overlay::{confirm, toast_error, Ask};
use crate::i18n::{tr, trf};
use crate::state::ME;
use dioxus::prelude::*;
use nrzx_shared::agents::{CleanupReport, CleanupRequest, CleanupResult};

fn human(b: u64) -> String {
    let b = b as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.0} MB", b / 1e6)
    } else if b >= 1e3 {
        format!("{:.0} kB", b / 1e3)
    } else {
        format!("{b:.0} B")
    }
}

#[component]
pub fn CleanupSettings() -> Element {
    let mut report = use_signal(|| None::<CleanupReport>);
    let mut busy = use_signal(|| false);
    let mut note = use_signal(String::new);
    let admin = ME.read().as_ref().is_some_and(|m| m.is_admin);
    let reload = move || {
        spawn(async move {
            match api::get::<CleanupReport>("/cleanup").await {
                Ok(r) => report.set(Some(r)),
                Err(e) => toast_error(e),
            }
        });
    };
    use_hook(move || if admin { reload() });
    let clean = move |keys: Vec<String>, what: String| {
        spawn(async move {
            let ask = Ask::new(tr("Aufräumen?"), trf("{0} wird gelöscht. Das lässt sich nicht rückgängig machen.", &[&what])).confirm(tr("Löschen")).destructive();
            if !confirm(ask).await {
                return;
            }
            busy.set(true);
            match api::post::<CleanupResult, _>("/cleanup", &CleanupRequest { keys }).await {
                Ok(r) => {
                    note.set(if r.errors.is_empty() { trf("{0} freigegeben.", &[&human(r.freed_bytes)]) } else { trf("{0} freigegeben, aber: {1}", &[&human(r.freed_bytes), &r.errors.join("; ")]) });
                    report.set(Some(r.report));
                }
                Err(e) => toast_error(e),
            }
            busy.set(false);
        });
    };
    rsx! {
        div { class: "flex flex-col gap-6",
            Section {
                title: tr("Speicher"),
                description: tr("Alles, was nrzX und die Agenten auf diesem Rechner angelegt haben – Docker-Container, Volumes und Images, Build-Ordner, Caches. Hier lässt es sich ohne Spuren wieder entfernen. Deine Projekte und Chats bleiben unberührt."),
                actions: rsx! {
                    button { class: "{btn(BTN_OUTLINE)} {BTN_SM}", disabled: busy() || !admin, onclick: move |_| reload(),
                        icons::RefreshCw { class: "size-4" }
                        {tr("Neu prüfen")}
                    }
                    if let Some(r) = report() {
                        button {
                            class: "{btn(BTN_PRIMARY)} {BTN_SM}",
                            disabled: busy() || !admin,
                            onclick: {
                                let keys: Vec<String> = r.categories.iter().filter(|c| c.count > 0).map(|c| c.key.clone()).collect();
                                move |_| clean(keys.clone(), tr("Alles aus dieser Liste"))
                            },
                            icons::Trash2 { class: "size-4" }
                            {tr("Alles aufräumen")}
                        }
                    }
                },
                if !admin {
                    Callout { text: tr("Aufräumen dürfen nur Administratoren.") }
                } else {
                    if !note().is_empty() {
                        div { class: "mb-4", Callout { text: note() } }
                    }
                    match report() {
                        None => rsx! { Loading {} },
                        Some(r) => rsx! {
                            if !r.docker_available {
                                div { class: "mb-4", Callout { text: tr("Docker wurde nicht gefunden – dann gibt es dazu nichts aufzuräumen.") } }
                            }
                            div { class: "divide-y",
                                for c in r.categories.clone() {
                                    div { key: "{c.key}", class: "flex items-start gap-4 py-3",
                                        div { class: "min-w-0 flex-1",
                                            div { class: "font-medium", "{tr(&c.label)}" }
                                            div { class: "text-sm text-muted-foreground", "{tr(&c.description)}" }
                                            if !c.items.is_empty() {
                                                div { class: "mt-1 truncate text-xs text-muted-foreground", title: "{c.items.join(\"\\n\")}", "{c.items.join(\", \")}" }
                                            }
                                        }
                                        div { class: "shrink-0 text-right text-sm tabular-nums",
                                            div { class: "font-medium", "{human(c.bytes)}" }
                                            div { class: "text-xs text-muted-foreground", {trf("{0} Einträge", &[&c.count])} }
                                        }
                                        button {
                                            class: "{btn(BTN_OUTLINE)} {BTN_SM}",
                                            disabled: busy() || c.count == 0,
                                            onclick: {
                                                let (k, l) = (c.key.clone(), tr(&c.label));
                                                move |_| clean(vec![k.clone()], l.clone())
                                            },
                                            {tr("Leeren")}
                                        }
                                    }
                                }
                            }
                        },
                    }
                }
            }
        }
    }
}
