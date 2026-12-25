//! The Windows half of `--no-clobber`'s commit (L2-WRT-023): one move that
//! publishes the finished temp file under its final name, or fails because the
//! name is taken, and can never replace a file.
//!
//! `MoveFileExW` with no flags is that move. Without `MOVEFILE_REPLACE_EXISTING`
//! it refuses an existing destination with `ERROR_ALREADY_EXISTS`, and within
//! one volume -- the temp file always sits beside its destination -- it is a
//! rename: atomic, the file complete under the new name or not there at all. It
//! works on every filesystem Windows can rename on, FAT and exFAT included, so
//! Windows needs no fallback. The standard library reaches it only with the
//! replace flag set (`std::fs::rename`), which is why it is declared here.
//!
//! This file holds the crate's only `unsafe` code. The crate denies
//! `unsafe_code`; this module alone allows it, so any new use elsewhere has to
//! widen that exception in review.
#![allow(unsafe_code)]

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

#[link(name = "kernel32")]
unsafe extern "system" {
    /// `BOOL MoveFileExW(LPCWSTR lpExistingFileName, LPCWSTR lpNewFileName,
    /// DWORD dwFlags)`: nonzero on success; on failure zero, with the reason in
    /// `GetLastError`, which `io::Error::last_os_error` reads.
    fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
}

/// Move `from` to `to`, refusing an existing `to`: `Ok(())` once `to` holds
/// the file (and `from` is gone), an error of kind `AlreadyExists` when `to`
/// was taken, any other error otherwise. Neither path is touched on failure.
pub(super) fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    let from = wide_verbatim(from)?;
    let to = wide_verbatim(to)?;
    // SAFETY: both pointers come from live `Vec<u16>`s that end in the NUL
    // `wide_verbatim` appended and hold no other NUL, which is what
    // `MoveFileExW` requires of its `LPCWSTR` arguments; it only reads them, and
    // they outlive the call. A flags value of 0 is valid and asks for no
    // replacement, no copy across volumes and no delayed move.
    let moved = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) };
    if moved == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// `path` as a NUL-terminated wide string in the `\\?\` form, which Win32
/// takes past `MAX_PATH` (260 characters) as `std::fs` does for its own calls:
/// the absolute path from `GetFullPathNameW` (`std::path::absolute`), then
/// `\\?\` before a drive path or `\\?\UNC\` in place of a share's `\\`.
fn wide_verbatim(path: &Path) -> io::Result<Vec<u16>> {
    let absolute = std::path::absolute(path)?;
    let text: Vec<u16> = absolute.as_os_str().encode_wide().collect();
    if text.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a path holds a NUL character",
        ));
    }
    let wide = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
    let mut out = if text.starts_with(&wide(r"\\?\")) || text.starts_with(&wide(r"\\.\")) {
        Vec::new()
    } else if text.starts_with(&wide(r"\\")) {
        let mut prefix = wide(r"\\?\UNC");
        prefix.extend_from_slice(&text[1..]);
        return Ok(terminated(prefix));
    } else {
        wide(r"\\?\")
    };
    out.extend_from_slice(&text);
    Ok(terminated(out))
}

fn terminated(mut wide: Vec<u16>) -> Vec<u16> {
    wide.push(0);
    wide
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(wide: &[u16]) -> String {
        String::from_utf16(&wide[..wide.len() - 1]).unwrap()
    }

    /// Drive, share and already-verbatim paths each take the form Win32 reads
    /// past `MAX_PATH`, NUL-terminated.
    /// Requirements: L2-WRT-023
    #[test]
    fn paths_become_verbatim() {
        assert_eq!(
            text(&wide_verbatim(Path::new(r"C:\data\a.csv")).unwrap()),
            r"\\?\C:\data\a.csv"
        );
        assert_eq!(
            text(&wide_verbatim(Path::new(r"\\server\share\a.csv")).unwrap()),
            r"\\?\UNC\server\share\a.csv"
        );
        assert_eq!(
            text(&wide_verbatim(Path::new(r"\\?\C:\a.csv")).unwrap()),
            r"\\?\C:\a.csv"
        );
        assert_eq!(
            wide_verbatim(Path::new(r"C:\a.csv")).unwrap().last(),
            Some(&0)
        );
    }

    /// The move publishes into a free name, refuses a taken one without
    /// touching either file, and reaches past `MAX_PATH`.
    /// Requirements: L2-WRT-023
    #[test]
    fn moves_into_a_free_name_and_refuses_a_taken_one() {
        let dir = std::env::temp_dir().join(format!("aero1553-mfx-{}", std::process::id()));
        let deep = dir.join("d".repeat(120)).join("e".repeat(120));
        std::fs::create_dir_all(&deep).unwrap();
        let from = deep.join("from.tmp");
        let to = deep.join("to.csv");
        assert!(to.as_os_str().len() > 260);
        std::fs::write(&from, b"new").unwrap();
        move_no_replace(&from, &to).unwrap();
        assert!(!from.exists());
        assert_eq!(std::fs::read(&to).unwrap(), b"new");

        std::fs::write(&from, b"second").unwrap();
        let err = move_no_replace(&from, &to).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(&to).unwrap(),
            b"new",
            "the taken name is untouched"
        );
        assert_eq!(std::fs::read(&from).unwrap(), b"second");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
