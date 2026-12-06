//! While a scene is read again with more rows (`language::rows`, `from_file::grow_rows`), what
//! is said of the rows already on screen is drawn at once: a big scene takes seconds to read
//! (ola's, 1.3–6 s), and its lists stood still that long. The reading is slowed here with
//! `PLEAMAR_ROWS_SLOW_MS`, as a big scene's is, and filmed (`--film`, on a virtual clock): a
//! keyed chat of 40 records that grows to 120 (a row turned red, a row folded open), and a
//! window the layout works out whose slice goes from 40 to 100 (scrolled, the slice that comes
//! is drawn); and two lists stuck to their end, keyed and not, that grow past their rows (never
//! drawn empty meanwhile).
//! Without a card to paint with, it says so and passes:
//! `cargo test --release --test rows_grow_live -- --ignored`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn has_card() -> bool {
    let instance = wgpu::Instance::default();
    pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).is_ok()
}

const FPS: u32 = 20;

/// Films `scene` (in `tests/`) with the `--mouse` script, every reading with more rows 20 s slower
/// (none comes while it is filmed): its frames, one every 1/`FPS` s.
fn film(scene: &str, script: &str, seconds: &str) -> Vec<image::RgbaImage> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("rows-grow-live-{}-{scene}", std::process::id()));
    let home = dir.join("home");
    for d in [".config", ".cache", ".local/share", ".local/state", "run"] {
        std::fs::create_dir_all(home.join(d)).unwrap();
    }
    let frames = dir.join("frames");
    std::fs::create_dir_all(&frames).unwrap();
    let scene = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join(scene);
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
        .env("PLEAMAR_NO_SKILL_REFRESH", "1")
        .env("PLEAMAR_ROWS_SLOW_MS", "20000");
    c.arg("--scene").arg(&scene).arg("--film").arg(&frames).args(["--no-hud", "--seconds", seconds, "--fps", &FPS.to_string(), "--mouse", script]);
    let done = c.output().expect("pleamar runs");
    let mut names: Vec<PathBuf> = std::fs::read_dir(&frames).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|x| x == "png")).collect();
    names.sort();
    let imgs = names.iter().map(|p| image::open(p).unwrap().to_rgba8()).collect();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(done.status.success(), "the film failed: {}", String::from_utf8_lossy(&done.stderr));
    imgs
}

#[test]
#[ignore = "films with a graphics card; run with --ignored"]
fn what_is_said_of_the_rows_on_screen_is_drawn_while_more_are_made() {
    if !has_card() {
        eprintln!("no graphics card: not filmed");
        return;
    }
    let frames = film("rows-grow-live.plm", "emit:grow@300 emit:hot@600 emit:fold@900 emit:jump@1200", "2.5");
    assert!(frames.len() as u32 >= 2 * FPS, "a film of 2.5 s: {} frames", frames.len());
    let at = |ms: u32| &frames[((ms * FPS / 1000) as usize).min(frames.len() - 1)];
    let red = |img: &image::RgbaImage, x: f32, y: f32| {
        // The film is at the scene's size or a multiple of it (the output's scale).
        let s = img.width() as f32 / 300.0;
        let p = img.get_pixel((x * s) as u32, (y * s) as u32);
        p[0] > 200 && p[1] < 60 && p[2] < 60
    };
    let blue = |img: &image::RgbaImage, x: f32, y: f32| {
        let s = img.width() as f32 / 300.0;
        let p = img.get_pixel((x * s) as u32, (y * s) as u32);
        p[2] > 120 && p[0] < 100
    };
    // The chat's rows are 16 high, 2 apart, from y 10: the third (index 2) at 46–62.
    let before = at(550);
    assert!(blue(before, 80.0, 54.0) && !red(before, 80.0, 54.0), "the third row is blue before it is turned red");
    // Turned red at 600 ms, past the rows made (the chat has 120 records, 48 made): drawn 100 ms on.
    assert!(red(at(700), 80.0, 54.0), "the row turned red is drawn red at once, while more rows are made");
    // The second row folded open at 900 (40 high): the third goes down to 70–86.
    let folded = at(1000);
    assert!(red(folded, 80.0, 78.0), "the row folded open pushes the next one down at once");
    assert!(blue(folded, 80.0, 54.0), "where the third row was is now the second, open");
    // The window: record 0 marked at its top, then scrolled 400 (20 rows of 20) at 1200: its
    // first row seen is record 20, marked, and the ones under it are not.
    assert!(red(before, 225.0, 20.0) && !red(before, 225.0, 40.0), "the window starts with record 0, marked");
    let scrolled = at(2400);
    assert!(red(scrolled, 225.0, 20.0), "the window scrolled shows the slice that came: record 20 at its top");
    assert!(!red(scrolled, 225.0, 40.0) && !red(scrolled, 225.0, 100.0), "and records 21 and 24 under it, not marked");
}

/// A list stuck to its end that goes past its rows while more are made is drawn as long as the
/// rows it has, not empty: a window the layout works out goes by its `total`, past them.
#[test]
#[ignore = "films with a graphics card; run with --ignored"]
fn a_list_past_its_rows_is_never_drawn_empty_while_more_are_made() {
    if !has_card() {
        eprintln!("no graphics card: not filmed");
        return;
    }
    let frames = film("rows-grow-end.plm", "emit:g1@1000 emit:g2@2000 emit:pre@3000 emit:g3@4000", "5");
    assert!(frames.len() as u32 >= 4 * FPS, "a film of 5 s: {} frames", frames.len());
    // A list drawn: some pixel of its column, down its whole height, is not black.
    let drawn = |img: &image::RgbaImage, x: f32| {
        let s = img.width() as f32 / 320.0;
        (12..288).step_by(4).any(|y| img.get_pixel((x * s) as u32, (y as f32 * s) as u32).0[..3].iter().any(|c| *c > 40))
    };
    for (k, img) in frames.iter().enumerate().skip(2) {
        assert!(drawn(img, 80.0), "frame {k}: the keyed list is drawn");
        assert!(drawn(img, 240.0), "frame {k}: the list without key is drawn");
    }
}
