//! GPUI tests: system icon overlays (the badge in an icon's bottom-left corner). A fake shell
//! answers; no overlay handler of this machine is loaded.

use std::time::{Duration, Instant};

use super::*;
use crate::explorer::ViewMode;
use crate::explorer::drawn;

const DIR: &str = r"C:\overlays";

fn open_with(
    cx: &mut TestAppContext,
    shell: Arc<FakeShell>,
    entries: Vec<Entry>,
) -> (Entity<Explorer>, &mut VisualTestContext) {
    let fs = FakeFs::new();
    fs.insert_dir(DIR, entries);
    let (view, cx) = setup(cx, fs, shell, DIR);
    wait_until(cx, &view, "load", loaded(DIR));
    (view, cx)
}

fn draw_until_marks(cx: &mut VisualTestContext, what: &str, pred: impl Fn(&drawn::Drawn) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        drawn::take();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let got = drawn::take();
        if pred(&got) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn marks_of<'a>(
    drawn: &'a drawn::Drawn,
    name: &str,
) -> Option<&'a std::collections::BTreeSet<String>> {
    drawn.get(name)
}

/// The fake shell's overlay is drawn on the file that has one. A link keeps its arrow and takes
/// no overlay. A shortcut's icon already has the arrow, so it takes none either.
#[gpui::test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn overlays_are_drawn_and_shortcuts_keep_their_arrow(cx: &mut TestAppContext) {
    let shell = Arc::new(FakeShell::default());
    shell
        .overlay_names
        .lock()
        .extend(["plain.txt".into(), "jump".into(), "note.lnk".into()]);
    let (_view, cx) = open_with(
        cx,
        Arc::clone(&shell),
        vec![
            file("plain.txt", 1),
            Entry::new("jump", EntryKind::Link { is_dir: false }, 1, None, 0),
            file("note.lnk", 1),
            file("other.txt", 1),
        ],
    );
    draw_until_marks(cx, "the overlay", |got| {
        marks_of(got, "plain.txt").is_some_and(|m| m.contains("overlay"))
    });
    drawn::take();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let got = drawn::take();
    let plain = marks_of(&got, "plain.txt").expect("plain.txt drawn");
    assert!(plain.contains("overlay"), "{plain:?}");
    let jump = marks_of(&got, "jump").expect("jump drawn");
    assert!(jump.contains("link arrow"), "{jump:?}");
    assert!(!jump.contains("overlay"), "{jump:?}");
    let note = marks_of(&got, "note.lnk").expect("note.lnk drawn");
    assert!(!note.contains("overlay"), "{note:?}");
    let other = marks_of(&got, "other.txt").expect("other.txt drawn");
    assert!(!other.contains("overlay"), "{other:?}");
}

/// A slow overlay query does not hold the listing, a thumbnail, or the context menu. The overlay
/// arrives afterwards.
#[gpui::test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_slow_overlay_does_not_hold_the_list_thumbnails_or_the_menu(cx: &mut TestAppContext) {
    let shell = Arc::new(FakeShell::default());
    shell.overlay_names.lock().push("plain.txt".into());
    *shell.overlay_delay.lock() = Duration::from_secs(2);
    let started = Instant::now();
    let (view, cx) = open_with(
        cx,
        Arc::clone(&shell),
        vec![file("plain.txt", 1), file("tool.exe", 1)],
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "listing waited for the overlay: {:?}",
        started.elapsed()
    );
    view.update(cx, |v, _| {
        assert_eq!(names(v), ["plain.txt", "tool.exe"]);
    });

    // The program's own icon is asked of the shell while the overlay is still waiting.
    let deadline = Instant::now() + Duration::from_secs(5);
    while shell.icons.lock().is_empty() {
        assert!(
            Instant::now() < deadline,
            "the program icon waited for the overlay"
        );
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }

    right_click(&view, cx, Some(0));
    assert!(
        menu_labels(&view, cx).is_some(),
        "the context menu waited for the overlay"
    );

    draw_until_marks(cx, "the late overlay", |got| {
        marks_of(got, "plain.txt").is_some_and(|m| m.contains("overlay"))
    });
}

/// Once an overlay is known it is read from the cache: drawing again does not ask the shell.
#[gpui::test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_known_overlay_is_not_asked_again(cx: &mut TestAppContext) {
    let shell = Arc::new(FakeShell::default());
    shell.overlay_names.lock().push("plain.txt".into());
    let (_view, cx) = open_with(cx, Arc::clone(&shell), vec![file("plain.txt", 1)]);
    draw_until_marks(cx, "the overlay", |got| {
        marks_of(got, "plain.txt").is_some_and(|m| m.contains("overlay"))
    });
    let asked = shell.overlays.lock().len();
    assert!(asked >= 1, "the overlay was asked");
    for _ in 0..5 {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }
    assert_eq!(
        shell.overlays.lock().len(),
        asked,
        "a cached overlay was asked again"
    );
}

/// Paths that aren't on a local disk are not handed to the overlay query.
#[test]
fn overlays_are_not_asked_off_the_disk() {
    use crate::overlay_host::may_ask;
    assert!(may_ask(Path::new(r"C:\overlays\plain.txt")));
    assert!(!may_ask(Path::new(r"\\server\share\plain.txt")));
    assert!(!may_ask(Path::new("sftp://u@h/x")));
    assert!(!may_ask(Path::new("mtp://phone/DCIM")));
    assert!(!may_ask(Path::new("archive://C:/docs/pack.zip!/a.txt")));
    for root in crate::platform::sys::network_drive_roots() {
        assert!(
            !may_ask(&root.join("plain.txt")),
            "mapped drive {}",
            root.display()
        );
    }
}

/// The photo wall draws the same overlay on an item that shows its icon.
#[gpui::test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn photos_draw_the_overlay(cx: &mut TestAppContext) {
    let shell = Arc::new(FakeShell::default());
    shell.overlay_names.lock().push("plain.txt".into());
    let (view, cx) = open_with(cx, Arc::clone(&shell), vec![file("plain.txt", 1)]);
    view.update(cx, |v, cx| v.pick_view_mode(ViewMode::Photos, cx));
    cx.run_until_parked();
    draw_until_marks(cx, "the overlay on the photo wall", |got| {
        marks_of(got, "plain.txt").is_some_and(|m| m.contains("overlay"))
    });
}

/// A folder listed again asks for the overlays of the items still on screen.
#[gpui::test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_relisted_folder_asks_for_overlays_again(cx: &mut TestAppContext) {
    let shell = Arc::new(FakeShell::default());
    shell.overlay_names.lock().push("plain.txt".into());
    let (view, cx) = open_with(cx, Arc::clone(&shell), vec![file("plain.txt", 1)]);
    draw_until_marks(cx, "the overlay", |got| {
        marks_of(got, "plain.txt").is_some_and(|m| m.contains("overlay"))
    });
    let asked = shell.overlays.lock().len();
    cx.simulate_keystrokes("f5");
    let deadline = Instant::now() + Duration::from_secs(12);
    while shell.overlays.lock().len() <= asked {
        assert!(
            Instant::now() < deadline,
            "the overlay was not asked again after the folder was listed again"
        );
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
    wait_until(cx, &view, "reload", loaded(DIR));
    draw_until_marks(cx, "the overlay after the reload", |got| {
        marks_of(got, "plain.txt").is_some_and(|m| m.contains("overlay"))
    });
}
