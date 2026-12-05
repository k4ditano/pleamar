//! A film ends when nobody reads it, and never goes on for ever. Its clock is virtual and moves
//! only when a frame is written, so a render that stopped making frames went on round after round
//! (a film of ola's, left running by the hub that started it, ~28 min of a core); and one whose
//! output went into a pipe whose reader had gone had nobody to make it for. Filmed (`--film`):
//! `cargo test --release --test film_ends -- --ignored`. Without a card, it says so and passes.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn has_card() -> bool {
    let instance = wgpu::Instance::default();
    pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).is_ok()
}

/// pleamar filming tests/inner-rows-grow.plm for `seconds`, in a home of its own, with its output into pipes.
fn film(dir: &Path, seconds: &str, env: &[(&str, &str)]) -> (Child, PathBuf) {
    let home = dir.join("home");
    for d in [".config", ".cache", ".local/share", ".local/state", "run"] {
        std::fs::create_dir_all(home.join(d)).unwrap();
    }
    let frames = dir.join("frames");
    std::fs::create_dir_all(&frames).unwrap();
    let scene = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/inner-rows-grow.plm");
    let mut c = Command::new(env!("CARGO_BIN_EXE_pleamar"));
    c.env_clear();
    for keep in ["PATH", "LD_LIBRARY_PATH", "VK_ICD_FILENAMES", "VK_DRIVER_FILES", "LIBGL_ALWAYS_SOFTWARE", "WGPU_BACKEND", "WGPU_ADAPTER_NAME"] {
        if let Some(v) = std::env::var_os(keep) {
            c.env(keep, v);
        }
    }
    c.env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("XDG_RUNTIME_DIR", home.join("run"))
        .env("PLEAMAR_SOCKETS", home.join("run"))
        .env("PLEAMAR_NO_PORTAL", "1")
        .env("PLEAMAR_NO_SKILL_REFRESH", "1");
    for (k, v) in env {
        c.env(k, v);
    }
    c.arg("--scene").arg(&scene).arg("--film").arg(&frames).args(["--no-hud", "--reduced-motion", "--fps", "20", "--seconds", seconds]);
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    (c.spawn().expect("pleamar runs"), frames)
}

/// Waits for it to end, up to `most`: how it ended and when, or None (and it is killed).
fn ended(child: &mut Child, most: Duration) -> Option<(std::process::ExitStatus, Duration)> {
    let t = Instant::now();
    while t.elapsed() < most {
        if let Some(s) = child.try_wait().unwrap() {
            return Some((s, t.elapsed()));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

#[test]
#[ignore = "films with a graphics card; run with --ignored"]
fn a_film_whose_reader_has_gone_ends() {
    if !has_card() {
        eprintln!("no graphics card: not filmed");
        return;
    }
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("film-reader-gone-{}", std::process::id()));
    // Ten minutes of film at 20 frames a second: far more than the test waits.
    let (mut child, frames) = film(&dir, "600", &[]);
    // The reader goes: both ends it writes into are closed.
    drop(child.stdout.take());
    drop(child.stderr.take());
    let end = ended(&mut child, Duration::from_secs(30));
    let written = std::fs::read_dir(&frames).map_or(0, |d| d.count());
    let _ = std::fs::remove_dir_all(&dir);
    let (status, after) = end.expect("the film went on with nobody reading it");
    assert!(!status.success(), "a film given up says so in how it ends");
    assert!(after < Duration::from_secs(20), "it ended {after:?} after its reader went");
    assert!(written < 12_000, "every frame was made: {written}");
}

#[test]
#[ignore = "films with a graphics card; run with --ignored"]
fn a_film_that_makes_no_frame_for_too_long_ends() {
    if !has_card() {
        eprintln!("no graphics card: not filmed");
        return;
    }
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("film-stuck-{}", std::process::id()));
    // A patience shorter than any frame: the watchdog gives the film up at once.
    let (mut child, _) = film(&dir, "600", &[("PLEAMAR_FILM_PATIENCE", "0.01")]);
    let mut err = child.stderr.take().unwrap();
    let said = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut err, &mut s);
        s
    });
    let mut out = child.stdout.take().unwrap();
    let _ = std::thread::spawn(move || std::io::copy(&mut out, &mut std::io::sink()));
    let end = ended(&mut child, Duration::from_secs(30));
    let said = said.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let (status, _) = end.expect("the film went on without frames");
    assert!(!status.success(), "a film given up says so in how it ends: {said}");
    assert!(said.contains("the film ends here"), "it did not say why it ended: {said}");
}
