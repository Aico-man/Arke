//! System icon overlays: the badges File Explorer draws in a file icon's bottom-left corner.
//!
//! Overlay handlers are third-party shell extensions (`IShellIconOverlayIdentifier`). They load
//! only in the overlay host process (`arke.exe --overlay-host`), never in Arke. The query is the
//! same one File Explorer uses: `SHGetFileInfoW` with `SHGFI_ICON` and `SHGFI_OVERLAYINDEX`,
//! then the system image list's overlay picture. The overlay number is the top byte of `iIcon`.
//! Priority among handlers, and the limit of 15, stay with Windows.
//!
//! Whether any handler is registered is a registry read; it loads no DLL.

use std::mem::size_of;
use std::path::Path;
use std::sync::OnceLock;

use crate::windows::dragimage::{list_icon, list_of_size, list_sizes_for};
use crate::windows::fileops::Com;
use arke_core::thumbs::Thumbnail;
use arke_core::wide;
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use windows::Win32::UI::Controls::IImageList;
use windows::Win32::UI::Shell::{
    SHFILEINFOW, SHGFI_ICON, SHGFI_OVERLAYINDEX, SHGFI_SYSICONINDEX, SHGetFileInfoW, SHGetImageList,
};
use windows::core::Owned;

/// Where Windows lists the overlay handlers, machine-wide and per user.
const IDENTIFIERS: &str =
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\ShellIconOverlayIdentifiers";

/// Whether any icon overlay handler is registered. Read only; loads no handler.
pub fn registered() -> bool {
    static KNOWN: OnceLock<bool> = OnceLock::new();
    *KNOWN.get_or_init(|| {
        !crate::windows::reg_subkeys(HKEY_LOCAL_MACHINE, IDENTIFIERS).is_empty()
            || !crate::windows::reg_subkeys(HKEY_CURRENT_USER, IDENTIFIERS).is_empty()
    })
}

/// The overlay Windows draws on `path`'s icon, as a picture the size of an icon nearest `px`:
/// transparent except for the badge in the bottom-left corner. `None` when the file has no
/// overlay, or the shell has none for it. Call from a background thread in the overlay host.
pub fn icon_overlay(path: &Path, px: u32) -> Option<Thumbnail> {
    let _com = Com::init().ok()?;
    // Past `MAX_PATH` the shell takes the short form (#645).
    let form = crate::windows::long_path::shell_form(path);
    let w = wide(form.as_os_str());
    let mut info = SHFILEINFOW::default();
    // SAFETY: COM is initialized on this thread; w is NUL-terminated and outlives the call; info
    // is a correctly sized out struct. The file is read for its overlay, as File Explorer does.
    // SHGFI_OVERLAYINDEX fills the overlay only together with SHGFI_ICON.
    let ok = unsafe {
        SHGetFileInfoW(
            windows::core::PCWSTR(w.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&raw mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_SYSICONINDEX | SHGFI_OVERLAYINDEX,
        )
    };
    // SAFETY: SHGFI_ICON made this icon for the caller; destroyed on drop, after iIcon is read.
    let _icon = (!info.hIcon.is_invalid()).then(|| unsafe { Owned::new(info.hIcon) });
    if ok == 0 {
        return None;
    }
    // The overlay index sits in the top 8 bits of the 32-bit iIcon; 0 means none.
    let overlay = overlay_index(info.iIcon);
    if overlay == 0 {
        return None;
    }
    let overlay = i32::try_from(overlay).ok()?;
    list_sizes_for(px).into_iter().find_map(|side| {
        let list = list_of_size(side);
        // SAFETY: the system image list is a process-wide COM object.
        let images: IImageList = unsafe { SHGetImageList(i32::try_from(list).ok()?) }.ok()?;
        // SAFETY: a COM call on the image list.
        let index = unsafe { images.GetOverlayImage(overlay) }.ok()?;
        list_icon(list, index)
    })
}

/// Overlay index from `SHFILEINFOW.iIcon`: the top 8 bits of the 32-bit value.
fn overlay_index(i_icon: i32) -> u32 {
    ((i_icon as u32) >> 24) & 0xff
}

#[cfg(test)]
mod tests {
    use super::overlay_index;

    /// The shell packs the overlay in the top byte; bits 8–15 are still the icon index.
    #[test]
    fn overlay_index_is_the_top_byte_of_iicon() {
        assert_eq!(overlay_index(0x0500_0033), 5);
        assert_eq!(overlay_index(0x0000_0033), 0);
        assert_eq!(overlay_index(0x0200_0032), 2);
    }
}
