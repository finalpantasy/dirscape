//! The controller end to end, without a window or a GPU: an in-process index of a temp folder,
//! typed queries, keyboard preview and scene building.

use super::*;
use crate::gfx::text::TextShaper;
use crate::scene::Backdrop;
use std::time::{Duration, Instant};

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src/deep")).unwrap();
    std::fs::create_dir_all(root.join("media")).unwrap();
    std::fs::write(root.join("src/main.rs"), "fn main() {}\n".repeat(200)).unwrap();
    std::fs::write(root.join("src/deep/needle_file.txt"), "hello needle\n".repeat(50)).unwrap();
    std::fs::write(root.join("media/blob.bin"), vec![7u8; 300_000]).unwrap();
    std::fs::write(root.join("readme.md"), "# readme\n").unwrap();
    dir
}

fn pump(ui: &mut Ui, until: impl Fn(&Ui) -> bool) -> bool {
    let start = Instant::now();
    loop {
        ui.set_time(start.elapsed().as_secs_f32());
        ui.poll();
        ui.tick();
        if until(ui) {
            return true;
        }
        if start.elapsed() > Duration::from_secs(30) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn new_ui(dir: &tempfile::TempDir) -> Ui {
    let mut ui = Ui::new(
        UiOptions { path: Some(dir.path().to_path_buf()), force_local: true, persist: false },
        Arc::new(|| {}),
        true,
    );
    ui.main_resize(1280.0, 800.0, 1.0);
    ui
}

fn loaded(ui: &Ui) -> bool {
    ui.status.is_some() && !ui.scanning() && !ui.tree_loading && !ui.arena.is_empty() && ui.arena.nodes.len() > 4
}

#[test]
fn tree_loads_and_scene_builds() {
    let dir = fixture();
    let mut ui = new_ui(&dir);
    assert!(pump(&mut ui, loaded), "tree never loaded");
    assert!(ui.arena.nodes.iter().any(|n| n.name == "main.rs"), "main.rs missing from the tree");
    assert!(ui.arena.nodes.iter().any(|n| n.name == "blob.bin"));

    let mut shaper = TextShaper::new();
    let scene = ui.build_main(&mut shaper, 1280, 800, 1.0, Backdrop::Simulated);
    assert_eq!((scene.width, scene.height), (1280, 800));
    assert!(scene.cushions.len() >= 4, "treemap tiles: {}", scene.cushions.len());
    assert!(!scene.layers[0].texts.is_empty(), "header and side panel text");
    // A second build at another size and scale must not panic and must lay out again.
    let scene2 = ui.build_main(&mut shaper, 900, 600, 2.0, Backdrop::Flat(crate::scene::Rgba::new(0.1, 0.1, 0.1, 1.0)));
    assert_eq!((scene2.width, scene2.height), (900, 600));
    assert!(!scene2.cushions.is_empty());
}

#[test]
fn typing_searches_per_keystroke_and_space_previews() {
    let dir = fixture();
    let mut ui = new_ui(&dir);
    assert!(pump(&mut ui, loaded));

    for ch in "needle".chars() {
        ui.input(WinKind::Main, Input::Text(ch.to_string()));
    }
    assert_eq!(ui.search.query(), "needle");
    assert!(
        pump(&mut ui, |u| !u.search.loading && u.search.results.iter().any(|r| r.name == "needle_file.txt")),
        "results: {:?}",
        ui.search.results.iter().map(|r| &r.name).collect::<Vec<_>>()
    );

    // Tab into the list, Space opens the preview with the first 200 lines of the text file.
    ui.input(WinKind::Main, Input::Key(Key::Tab, Mods::default()));
    ui.input(WinKind::Main, Input::Key(Key::Space, Mods::default()));
    assert!(ui.search.preview.open);
    assert!(pump(&mut ui, |u| !matches!(u.search.preview.data, preview::PreviewData::Loading)));
    match &ui.search.preview.data {
        preview::PreviewData::Text { lines, .. } => assert!(lines[0].contains("hello needle")),
        other => panic!("expected a text preview, got {:?}", std::mem::discriminant(other)),
    }
    let mut shaper = TextShaper::new();
    let scene = ui.build_main(&mut shaper, 1280, 800, 1.0, Backdrop::Simulated);
    assert!(scene.layers[1].texts.iter().any(|t| t.text.contains("hello needle")), "preview text on the top layer");

    // Escape-style clear: emptying the field drops back to the largest-items list.
    ui.input(WinKind::Main, Input::Key(Key::Tab, Mods::default()));
    for _ in 0..6 {
        ui.input(WinKind::Main, Input::Key(Key::Backspace, Mods::default()));
    }
    assert!(!ui.search.active());
}

#[test]
fn popup_searches_and_sizes_to_content() {
    let dir = fixture();
    let mut ui = new_ui(&dir);
    assert!(pump(&mut ui, loaded));

    ui.popup_show();
    let empty = ui.popup_logical_size();
    ui.input(WinKind::Popup, Input::Text("blob".into()));
    assert!(pump(&mut ui, |u| !u.popup.search.loading && !u.popup.search.results.is_empty()));
    let with_results = ui.popup_logical_size();
    assert!(with_results.1 > empty.1, "popup grows with results: {empty:?} -> {with_results:?}");
    assert_eq!(ui.popup.search.results[0].name, "blob.bin");

    let mut shaper = TextShaper::new();
    let (w, h) = (with_results.0 as u32, with_results.1 as u32);
    let scene = ui.build_popup(&mut shaper, w, h, 1.0, Backdrop::Simulated);
    assert!(scene.layers[0].texts.iter().any(|t| t.text == "blob" || t.text.contains("blob")));

    // Enter opens the hit in the main window and closes the popup.
    ui.input(WinKind::Popup, Input::Key(Key::Enter, Mods::default()));
    let outs = ui.take_out();
    assert!(outs.contains(&UiOut::ShowMain) && outs.contains(&UiOut::HidePopup), "{outs:?}");
}

#[test]
fn navigation_zooms_into_folders_and_back() {
    let dir = fixture();
    let mut ui = new_ui(&dir);
    assert!(pump(&mut ui, loaded));
    let root = ui.cur.clone().unwrap();
    let src = dir.path().join("src").to_string_lossy().into_owned();
    ui.navigate(Some(src.clone()), true);
    assert!(pump(&mut ui, |u| u.cur.as_deref() == Some(src.as_str()) && !u.tree_loading && u.arena.root().path == src));
    assert!(ui.can_back());
    ui.go_back();
    assert!(pump(&mut ui, |u| u.cur.as_deref() == Some(root.as_str()) && !u.tree_loading && u.arena.root().path == root));
}

// ---- the Disks panel ----------------------------------------------------------------------

fn disks_ui(dir: &tempfile::TempDir) -> Ui {
    let mut ui = new_ui(dir);
    ui.set_disk_source(crate::diskdata::demo::factory());
    ui.set_mode(Mode::Disks);
    assert!(pump(&mut ui, |u| u.disks.snap.is_some()), "the disks were never read");
    ui
}

fn disk_texts(ui: &mut Ui) -> Vec<String> {
    let mut shaper = TextShaper::new();
    let scene = ui.build_main(&mut shaper, 1600, 1000, 1.0, Backdrop::Simulated);
    scene.layers.iter().flat_map(|l| l.texts.iter().map(|t| t.text.clone())).collect()
}

#[test]
fn disks_mode_lists_every_disk_and_keys_move_the_selection() {
    let dir = fixture();
    let mut ui = disks_ui(&dir);
    let texts = disk_texts(&mut ui);
    for needle in ["Example NVMe 2TB", "Example HDD 8TB", "Example USB SSD 2TB", "Good", "Warning", "Unknown", "Degraded"] {
        assert!(texts.iter().any(|t| t.contains(needle)), "missing {needle:?} in {texts:?}");
    }
    assert_eq!(ui.disks.sel, 0);
    ui.input(WinKind::Main, Input::Key(Key::Down, Mods::default()));
    ui.input(WinKind::Main, Input::Key(Key::Down, Mods::default()));
    assert_eq!(ui.disks.sel, 2);
    ui.input(WinKind::Main, Input::Key(Key::End, Mods::default()));
    assert_eq!(ui.disks.sel, 5);
    ui.input(WinKind::Main, Input::Key(Key::Down, Mods::default()));
    assert_eq!(ui.disks.sel, 5, "the selection stops at the last disk");
    // Escape leaves the panel; typing in the panel does not open the search field.
    ui.input(WinKind::Main, Input::Text("x".into()));
    assert_eq!(ui.search.query(), "");
    ui.input(WinKind::Main, Input::Key(Key::Escape, Mods::default()));
    assert_eq!(ui.mode, Mode::Explore);
}

#[test]
fn clicking_a_card_selects_it_and_shows_its_details() {
    let dir = fixture();
    let mut ui = disks_ui(&dir);
    let _ = disk_texts(&mut ui);
    let card = ui.hits.iter().find(|h| h.action == Action::DiskSelect(3)).expect("a card for disk 3").rect;
    let (cx, cy) = card.center();
    ui.input(WinKind::Main, Input::Down(cx, cy, Btn::Left));
    assert_eq!(ui.disks.sel, 3);
    let texts = disk_texts(&mut ui);
    assert!(texts.iter().any(|t| t == "Partitions (2)"), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("Archive") && t.contains("Storage Spaces")), "the RAID set is listed: {texts:?}");
}

/// The panel is read-only by construction: every clickable thing is a selection, a refresh or a
/// mode switch, and the commands it prints are text, not buttons.
#[test]
fn disks_panel_has_no_destructive_action_and_prints_the_commands() {
    let dir = fixture();
    let mut ui = disks_ui(&dir);
    ui.select_disk(3);
    let texts = disk_texts(&mut ui);
    assert!(!ui.hits.is_empty());
    for h in &ui.hits {
        assert!(
            matches!(h.action, Action::Noop | Action::Mode(_) | Action::DiskSelect(_) | Action::DiskRefresh),
            "unexpected action in the Disks panel: {:?}",
            h.action
        );
    }
    // The exact commands, real ids filled in, without --confirm; the hint says what to add.
    assert!(texts.iter().any(|t| t == "ds disk label I: <label>"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "ds disk format I: --fs ntfs"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "ds disk raid-scrub pool-archive"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "--confirm <serial-tail>"), "{texts:?}");
    assert!(texts.iter().all(|t| !t.starts_with("ds disk") || !t.contains("--confirm")), "a hint must not carry a confirmation");

    // Clicking every hit in turn never changes what the machine reports.
    let before = ui.disks.snap.as_ref().unwrap().layout.clone();
    let rects: Vec<Rect> = ui.hits.iter().map(|h| h.rect).collect();
    for r in rects {
        let (x, y) = r.center();
        ui.input(WinKind::Main, Input::Down(x, y, Btn::Left));
        let _ = disk_texts(&mut ui);
        if ui.mode != Mode::Disks {
            ui.set_mode(Mode::Disks);
        }
    }
    assert!(pump(&mut ui, |u| !u.disks.loading));
    assert_eq!(ui.disks.snap.as_ref().unwrap().layout, before);
}

#[test]
fn the_system_disk_offers_no_commands() {
    let dir = fixture();
    let mut ui = disks_ui(&dir);
    ui.select_disk(0);
    let texts = disk_texts(&mut ui);
    assert!(texts.iter().any(|t| t.contains("never changes it")), "{texts:?}");
    assert!(texts.iter().all(|t| !t.starts_with("ds disk ")), "no command for the system disk: {texts:?}");
}

#[test]
fn explore_mode_is_unchanged_by_the_mode_switch() {
    let dir = fixture();
    let mut ui = new_ui(&dir);
    assert!(pump(&mut ui, loaded));
    let mut shaper = TextShaper::new();
    let scene = ui.build_main(&mut shaper, 1280, 800, 1.0, Backdrop::Simulated);
    assert!(scene.cushions.len() >= 4);
    assert!(ui.hits.iter().any(|h| h.action == Action::Mode(Mode::Disks)), "the switch is in the header");
    // Switching to Disks and back keeps the tree and the treemap.
    ui.set_disk_source(crate::diskdata::demo::factory());
    ui.set_mode(Mode::Disks);
    ui.set_mode(Mode::Explore);
    let scene = ui.build_main(&mut shaper, 1280, 800, 1.0, Backdrop::Simulated);
    assert!(scene.cushions.len() >= 4);
}
