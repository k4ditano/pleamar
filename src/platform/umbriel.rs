//! Umbriel, through its own command line: `umbriel subscribe` keeps a
//! connection open and prints, as one JSON line, what changed.
//!
//! It is here for one thing the wayland protocols cannot say: how many windows
//! a workspace holds. `ext-workspace` (the generic path in `compositor`) names
//! the workspaces and says which one is active on each monitor, but not how
//! full each one is; Umbriel's IPC does, and a bar that draws a mark per
//! window needs it.

use super::SysValue;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

/// The IPC socket Umbriel leaves in the runtime dir, named after its wayland
/// display. `UMBRIEL_SOCKET`, which Umbriel hands to what it starts, is the
/// same one, and reaches programs it did not start.
fn socket() -> Option<String> {
    if let Ok(s) = std::env::var("UMBRIEL_SOCKET") {
        if !s.is_empty() {
            return Some(s);
        }
    }
    let base = std::env::var("XDG_RUNTIME_DIR").ok()?;
    let display = std::env::var("WAYLAND_DISPLAY").ok()?;
    Some(format!("{base}/umbriel-{display}.sock"))
}

fn on_path(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
}

/// If the socket is there, this is an Umbriel session (a stale one would not
/// answer, and then the subscription restarts until it does).
pub fn is_present() -> bool {
    socket().is_some_and(|s| std::path::Path::new(&s).exists()) && on_path("umbriel")
}

fn subscribe() -> std::io::Result<Child> {
    Command::new("umbriel").args(["subscribe", "workspaces"]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
}

/// One of the lines `umbriel subscribe workspaces` writes: the workspaces as
/// the service hands them to the logic, or nothing if the line is about
/// something else.
fn reported(line: &str) -> Option<SysValue> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    if v["event"].as_str() != Some("workspaces") {
        return None;
    }
    Some(workspaces(&v["data"]))
}

fn workspaces(data: &serde_json::Value) -> SysValue {
    let mut list: Vec<(i64, SysValue)> = data
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| {
            let index = w["index"].as_i64()?;
            // Umbriel numbers each output's workspaces from 1: they are the
            // places `workspaces.focus` and a bar's marks speak of.
            (index > 0).then(|| {
                (index, SysValue::Map(vec![
                    ("id".into(), SysValue::Num(index as f64)),
                    ("name".into(), SysValue::Text(w["name"].as_str().unwrap_or("").to_owned())),
                    // The one thing `ext-workspace` cannot say.
                    ("windows".into(), SysValue::Num(w["window_count"].as_f64().unwrap_or(0.0))),
                    ("monitor".into(), SysValue::Text(w["output"].as_str().unwrap_or("").to_owned())),
                    // Whether it is the active one on its output: what a bar per screen needs.
                    ("active".into(), SysValue::Bool(w["active"].as_bool() == Some(true))),
                ]))
            })
        })
        .collect();
    list.sort_by_key(|(id, _)| *id);
    // The focused one of the session (each output has its own active one).
    let active = data
        .as_array()
        .into_iter()
        .flatten()
        .find(|w| w["focused"].as_bool() == Some(true))
        .and_then(|w| w["index"].as_f64())
        .unwrap_or(0.0);
    SysValue::Map(vec![
        ("active".into(), SysValue::Num(active)),
        ("list".into(), SysValue::List(list.into_iter().map(|(_, v)| v).collect())),
    ])
}

pub fn service(name: &str, notify: Box<dyn Fn(SysValue) + Send>) -> bool {
    if name != "workspaces" || !is_present() {
        return false;
    }
    let Ok(mut child) = subscribe() else { return false };
    std::thread::Builder::new()
        .name("umbriel·workspaces".into())
        .spawn(move || {
            let mut last = String::new();
            let mut wait = 1u64;
            loop {
                if let Some(out) = child.stdout.take() {
                    for line in BufReader::new(out).lines().map_while(Result::ok) {
                        let Some(value) = reported(&line) else { continue };
                        // It answered: the next time it goes, the wait starts short again.
                        wait = 1;
                        let fingerprint = format!("{value:?}");
                        if fingerprint != last {
                            last = fingerprint;
                            notify(value);
                        }
                    }
                }
                let _ = child.wait();
                // Umbriel went (the session restarted, say): wait for it
                // again, less and less often, but never keep the old answer
                // on screen as if it were the current one.
                std::thread::sleep(std::time::Duration::from_secs(wait));
                wait = (wait * 2).min(30);
                // `umbriel` not there for a moment (an update, say): tried again later, not given up on.
                let Ok(next) = subscribe() else { continue };
                child = next;
            }
        })
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_counts_the_windows_umbriel_says() {
        let line = r#"{"data":[{"active":true,"focused":true,"id":"DP-3:1","index":1,"name":"1","output":"DP-3","window_count":2},{"active":false,"focused":false,"id":"DP-3:2","index":2,"name":"2","output":"DP-3","window_count":0}],"event":"workspaces"}"#;
        let report = format!("{:?}", reported(line).expect("the workspaces line is read"));
        assert!(report.contains(r#"("id", Num(1.0)), ("name", Text("1")), ("windows", Num(2.0)), ("monitor", Text("DP-3")), ("active", Bool(true))"#), "{report}");
        assert!(report.contains(r#"("windows", Num(0.0))"#), "{report}");
        assert!(report.starts_with(r#"Map([("active", Num(1.0)), ("list", List(["#), "{report}");
    }

    #[test]
    fn news_of_other_things_is_not_this_service() {
        assert!(reported(r#"{"data":[],"event":"windows"}"#).is_none());
        assert!(reported("not json").is_none());
    }
}
