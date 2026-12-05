//! Four things found building ola, filmed (`--film`) from their scenes in `tests/`:
//!
//! - `many-texts.plm`: six hundred texts in sight, then all of them changed. The texts laid out
//!   were kept up to 512 and then thrown away whole, so past that the window drew most of them
//!   blank, or with the words they had before (ola's diff page stopped showing its changes).
//! - `border-zero.plm`: `border: 0` on a layout painted it whole in the border's colour.
//! - `z-after-higher.plm`: a card with `z: 7` written after a `z: 9` and right after a catch over
//!   the whole window (no `z:`) was drawn, and pressed, under the catch.
//! - `zone-same-name.plm`: two parts each with a zone `openb` and its own press rule; both rules
//!   went to the second part's zone, and the first part's button did nothing (ola's turn card).
//!
//! Without a card to paint with, each says so and passes:
//! `cargo test --release --test render_fixes -- --ignored`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn has_card() -> bool {
    let instance = wgpu::Instance::default();
    pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).is_ok()
}

/// The frames of `scene` filmed for `seconds` (with a `--mouse` script if given), in order.
fn film(scene: &str, seconds: &str, mouse: Option<&str>) -> Vec<image::RgbaImage> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("render-fixes-{scene}-{}", std::process::id()));
    let home = dir.join("home");
    for d in [".config", ".cache", ".local/share", ".local/state", "run"] {
        std::fs::create_dir_all(home.join(d)).unwrap();
    }
    let frames = dir.join("frames");
    std::fs::create_dir_all(&frames).unwrap();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join(format!("{scene}.plm"));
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
        .env("PLEAMAR_NO_SKILL_REFRESH", "1");
    c.arg("--scene").arg(&path).arg("--film").arg(&frames).args(["--no-hud", "--seconds", seconds, "--fps", "10"]);
    if let Some(m) = mouse {
        c.args(["--mouse", m]);
    }
    let done = c.output().expect("pleamar runs");
    let said = String::from_utf8_lossy(&done.stderr).into_owned();
    let mut names: Vec<PathBuf> = std::fs::read_dir(&frames).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|x| x == "png")).collect();
    names.sort();
    let out = names.iter().map(|p| image::open(p).unwrap().to_rgba8()).collect();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(done.status.success(), "the film failed: {said}");
    out
}

/// The colour at (x, y) of the scene, in a frame filmed at `width` logical pixels or a multiple of them.
fn at(img: &image::RgbaImage, width: f32, x: f32, y: f32) -> [u8; 3] {
    let s = img.width() as f32 / width;
    let p = img.get_pixel((x * s) as u32, (y * s) as u32);
    [p[0], p[1], p[2]]
}

#[test]
#[ignore = "films with a graphics card; run with --ignored"]
fn six_hundred_texts_in_sight_are_all_drawn_and_redrawn() {
    if !has_card() {
        eprintln!("no graphics card: not filmed");
        return;
    }
    let frames = film("many-texts", "3", None);
    // Rows of texts, ten a row, from y 4, about 10 px apart: the first text of each, as ink down
    // the left edge. All drawn, the ink goes from the first row to the sixtieth with no row missing.
    let rows_drawn = |img: &image::RgbaImage| {
        let s = img.width() as f32 / 1000.0;
        let ink: Vec<f32> = (0..img.height()).filter(|&y| (4..30).any(|x| img.get_pixel((x as f32 * s) as u32, y)[0] < 128)).map(|y| y as f32 / s).collect();
        let widest_gap = ink.windows(2).map(|w| w[1] - w[0]).fold(0.0f32, f32::max);
        ink.first().is_some_and(|y| *y < 12.0) && ink.last().is_some_and(|y| *y > 600.0) && widest_gap < 9.0
    };
    // Before the change (1.5 s) and at the end.
    assert!(rows_drawn(&frames[12]), "every row of the first texts is drawn");
    assert!(rows_drawn(frames.last().unwrap()), "every row of the changed texts is drawn");
}

#[test]
#[ignore = "films with a graphics card; run with --ignored"]
fn a_border_of_zero_paints_nothing() {
    if !has_card() {
        eprintln!("no graphics card: not filmed");
        return;
    }
    let frames = film("border-zero", "0.3", None);
    let last = frames.last().expect("frames");
    let ground = [32, 32, 32];
    // Inside each layout, beside its red box: the ground, not the border's white.
    assert_eq!(at(last, 200.0, 12.0, 12.0), ground, "`border: 0, #fff` paints nothing");
    assert_eq!(at(last, 200.0, 45.0, 30.0), ground);
    assert_eq!(at(last, 200.0, 102.0, 12.0), ground, "`border: w, #fff` with w 0 paints nothing");
    assert_eq!(at(last, 200.0, 25.0, 25.0), [255, 0, 0], "what is inside is drawn");
}

#[test]
#[ignore = "films with a graphics card; run with --ignored"]
fn a_group_with_z_takes_the_press_over_a_catch_written_before_it() {
    if !has_card() {
        eprintln!("no graphics card: not filmed");
        return;
    }
    let frames = film("z-after-higher", "1", Some("150,100@200 click@400"));
    let last = frames.last().expect("frames");
    assert_eq!(at(last, 300.0, 70.0, 60.0), [0, 0, 255], "the card was pressed");
    assert_eq!(at(last, 300.0, 10.0, 10.0), [0, 0, 0], "the catch under it was not");
    assert_eq!(at(last, 300.0, 270.0, 170.0), [0, 255, 0], "the `z: 9` group is drawn, over the card's place");
}

#[test]
#[ignore = "films with a graphics card; run with --ignored"]
fn a_rule_takes_the_zone_of_its_own_part_when_two_share_a_name() {
    if !has_card() {
        eprintln!("no graphics card: not filmed");
        return;
    }
    let frames = film("zone-same-name", "1.2", Some("40,40@200 click@300 140,40@600 click@700"));
    // At 0.5 s the first button is pressed and the second not yet: before, the first did
    // nothing and the second ran both rules.
    let between = &frames[5];
    assert_eq!(at(between, 200.0, 40.0, 60.0), [0, 0, 255], "the first part's rule ran on its own button");
    assert_eq!(at(between, 200.0, 140.0, 60.0), [255, 0, 0], "and not the second part's");
    let last = frames.last().expect("frames");
    assert_eq!(at(last, 200.0, 40.0, 60.0), [0, 0, 255]);
    assert_eq!(at(last, 200.0, 140.0, 60.0), [0, 255, 0], "the second part's rule ran on its own button");
}
