//! A list that sticks to its end (`stick: end`) and grows a line at a time, as a reply streaming,
//! follows each line in one frame: its scroll does not travel a spring of ~35 frames for every
//! line, which kept the list moving —a round every frame— the whole time a reply came (P15).
//! Filmed (`--film --record`): `cargo test --release --test stick_follows -- --ignored`.
//! Without a card, it says so and passes.

use std::path::Path;
use std::process::Command;

fn has_card() -> bool {
    let instance = wgpu::Instance::default();
    pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).is_ok()
}

#[test]
#[ignore = "films with a graphics card; run with --ignored"]
fn a_list_at_its_end_follows_a_new_line_in_one_frame() {
    if !has_card() {
        eprintln!("no graphics card: not filmed");
        return;
    }
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("stick-follows-{}", std::process::id()));
    let home = dir.join("home");
    for d in [".config", ".cache", ".local/share", ".local/state", "run"] {
        std::fs::create_dir_all(home.join(d)).unwrap();
    }
    let frames = dir.join("frames");
    std::fs::create_dir_all(&frames).unwrap();
    let scene = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/stick-follows.plm");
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
    c.arg("--scene").arg(&scene).arg("--film").arg(&frames).args(["--no-hud", "--fps", "60", "--seconds", "8", "--record", "chat.scroll,chat.content"]);
    let done = c.output().expect("pleamar runs");
    let _ = std::fs::remove_dir_all(&dir);
    let out = String::from_utf8_lossy(&done.stdout).into_owned();
    assert!(done.status.success(), "the film failed: {}", String::from_utf8_lossy(&done.stderr));
    // ms, scroll, content: one line a frame.
    let rows: Vec<(f32, f32)> = out
        .lines()
        .filter_map(|l| {
            let mut v = l.split('\t').skip(1).map(|x| x.trim().parse::<f32>());
            Some((v.next()?.ok()?, v.next()?.ok()?))
        })
        .collect();
    assert!(rows.len() > 300, "too few frames recorded: {}", rows.len());
    // The view is 448 high: at its end, the scroll is the content less that.
    let grew = rows.windows(2).filter(|w| (w[1].1 - w[0].1).abs() > 0.01).count();
    let moved = rows.windows(2).filter(|w| (w[1].0 - w[0].0).abs() > 0.01).count();
    let away = rows.iter().skip(30).filter(|r| (r.1 - 448.0 - r.0).abs() > 0.5).count();
    assert!(grew >= 2, "the list did not grow: {grew}");
    // A frame for each line (the one after it was measured), not ~35.
    assert!(moved <= grew + 1, "the scroll moved in {moved} frames for {grew} new lines");
    assert!(away <= grew + 1, "it was away from its end in {away} frames for {grew} new lines");
    let last = rows.last().unwrap();
    assert!((last.1 - 448.0 - last.0).abs() < 0.01, "it did not end at its end: {last:?}");
}
