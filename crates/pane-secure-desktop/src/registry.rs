//! Texts in the registry.

use anyhow::Result;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
use windows::Win32::System::Registry::{
    HKEY, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::core::PCWSTR;

pub fn read(root: HKEY, key: PCWSTR, name: PCWSTR) -> Option<String> {
    let mut text = [0u16; 1024];
    let mut size = size_of_val(&text) as u32;
    // SAFETY: the size is that of the buffer.
    let found = unsafe {
        RegGetValueW(
            root,
            key,
            name,
            RRF_RT_REG_SZ,
            None,
            Some(text.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    // It ends with a zero.
    let len = (size as usize / 2).saturating_sub(1);
    found
        .is_ok()
        .then(|| String::from_utf16_lossy(&text[..len]))
}

/// `None` removes it, and is fine if it is not there.
pub fn write(root: HKEY, key: PCWSTR, name: PCWSTR, value: Option<&str>) -> Result<()> {
    // SAFETY: the size is that of the text with its zero.
    unsafe {
        match value {
            Some(value) => {
                let text: Vec<u16> = value.encode_utf16().chain([0]).collect();
                let size = size_of_val(&text[..]) as u32;
                let data = Some(text.as_ptr().cast());
                RegSetKeyValueW(root, key, name, REG_SZ.0, data, size).ok()?;
            }
            None => match RegDeleteKeyValueW(root, key, name) {
                ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => {}
                other => other.ok()?,
            },
        }
    }
    Ok(())
}
