//! Right click on a row, as in File Explorer: on the icon or a cell's text it opens the item's
//! menu; on the blank space of a row that isn't selected (after a short name, between columns)
//! it opens the folder menu. A row that is already selected opens the item's menu from its
//! blank space too.

use super::*;
use crate::prefs::Col;
use gpui::{Bounds, Modifiers, MouseButton, Pixels, Point, point, px};

const NAMES: [&str; 3] = ["a.txt", "b.txt", "c.txt"];

fn open_rows(cx: &mut TestAppContext) -> (Entity<Explorer>, &mut VisualTestContext) {
    let fs = FakeFs::new();
    let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs.insert_dir(
        r"C:\r",
        NAMES
            .iter()
            .map(|n| Entry::new(*n, EntryKind::File, 1, Some(modified), 0))
            .collect(),
    );
    let (ws, cx) = setup_workspace_with(cx, fs, Arc::default(), r"C:\r");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"C:\r"));
    cx.simulate_resize(gpui::size(px(1400.), px(800.)));
    cx.run_until_parked();
    (view, cx)
}

fn drawn(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
    cx.debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} not drawn"))
}

fn column(view: &Entity<Explorer>, cx: &mut VisualTestContext, col: Col) -> (Pixels, Pixels) {
    view.update(cx, |v, _| v.header_columns_for_test())
        .into_iter()
        .find(|(c, _, _)| *c == col)
        .map_or_else(
            || panic!("{col:?} should be shown"),
            |(_, left, width)| (left, width),
        )
}

fn right_click_at(cx: &mut VisualTestContext, at: Point<Pixels>) {
    cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::none());
    cx.simulate_mouse_up(at, MouseButton::Right, Modifiers::none());
    cx.run_until_parked();
}

fn folder_menu(labels: &[String]) -> bool {
    labels.first() == Some(&format!("{} ›", t!("menu.new")))
}

fn item_menu(labels: &[String]) -> bool {
    labels.contains(&t!("menu.open").into_owned()) && !folder_menu(labels)
}

#[gpui::test]
fn a_right_click_on_the_blank_after_a_short_name_opens_the_folder_menu(cx: &mut TestAppContext) {
    let (view, cx) = open_rows(cx);
    let name = drawn(cx, "name:b.txt");
    let first = drawn(cx, "name:a.txt").center();
    cx.simulate_click(first, Modifiers::none());
    assert_eq!(view.update(cx, |v, _| selected_names(v)), ["a.txt"]);

    let (left, width) = column(&view, cx, Col::Name);
    let x = name.right() + px(40.);
    assert!(x < left + width, "still in the Name column");
    right_click_at(cx, point(x, name.center().y));

    let labels = menu_labels(&view, cx).expect("folder menu");
    assert!(folder_menu(&labels), "{labels:?}");
    assert!(
        view.update(cx, |v, _| v.selection.is_empty()),
        "the folder menu clears the selection"
    );
}

#[gpui::test]
fn a_right_click_on_the_name_or_the_date_opens_the_item_menu(cx: &mut TestAppContext) {
    let (view, cx) = open_rows(cx);
    let name = drawn(cx, "name:b.txt");
    right_click_at(cx, name.center());
    let labels = menu_labels(&view, cx).expect("item menu");
    assert!(item_menu(&labels), "name: {labels:?}");
    assert_eq!(view.update(cx, |v, _| selected_names(v)), ["b.txt"]);
    cx.simulate_keystrokes("escape");

    let (left, _) = column(&view, cx, Col::Modified);
    let date = point(left + px(6.), name.center().y);
    right_click_at(cx, date);
    let labels = menu_labels(&view, cx).expect("item menu");
    assert!(item_menu(&labels), "date: {labels:?}");
    assert_eq!(view.update(cx, |v, _| selected_names(v)), ["b.txt"]);
    cx.simulate_keystrokes("escape");

    let (left, _) = column(&view, cx, Col::Type);
    let kind = point(left + px(6.), name.center().y);
    right_click_at(cx, kind);
    let labels = menu_labels(&view, cx).expect("item menu");
    assert!(item_menu(&labels), "type: {labels:?}");
    assert_eq!(view.update(cx, |v, _| selected_names(v)), ["b.txt"]);
}

#[gpui::test]
fn a_right_click_on_the_blank_of_a_selected_row_opens_the_item_menu(cx: &mut TestAppContext) {
    let (view, cx) = open_rows(cx);
    let name = drawn(cx, "name:a.txt");
    cx.simulate_click(name.center(), Modifiers::none());
    assert_eq!(view.update(cx, |v, _| selected_names(v)), ["a.txt"]);

    let (left, width) = column(&view, cx, Col::Name);
    let x = name.right() + px(40.);
    assert!(x < left + width, "still in the Name column");
    right_click_at(cx, point(x, name.center().y));

    let labels = menu_labels(&view, cx).expect("item menu");
    assert!(item_menu(&labels), "{labels:?}");
    assert_eq!(view.update(cx, |v, _| selected_names(v)), ["a.txt"]);
}
