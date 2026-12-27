//! Files other users of the machine must not read, and dates in file names.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

/// Creates the directory for its owner only. On Windows it inherits the parent's permissions.
pub fn private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// Replaces a file in one step, readable by its owner only.
pub fn write_private(path: &Path, content: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension("new");
    let _ = fs::remove_file(&temporary);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temporary)?;
    file.write_all(content)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)
}

/// Makes sure that what was renamed in this directory stays so after a power failure. Windows has no way
/// to ask for that.
pub fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Gives `path` the owner of `like`, for files the administrator creates for the service.
pub fn same_owner(path: &Path, like: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let owner = fs::metadata(like)?;
        std::os::unix::fs::chown(path, Some(owner.uid()), Some(owner.gid()))?;
    }
    #[cfg(not(unix))]
    let _ = (path, like);
    Ok(())
}

/// Held while a process uses the data directory.
#[derive(Debug)]
pub struct Lock(#[allow(dead_code)] File);

pub fn lock(data_dir: &Path) -> Result<Lock, String> {
    let path = data_dir.join("lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Lock(file)),
        Err(fs::TryLockError::WouldBlock) => Err(format!(
            "{} is in use by a running kybisis",
            data_dir.display()
        )),
        Err(fs::TryLockError::Error(e)) => Err(format!("{}: {e}", path.display())),
    }
}

fn is_leap(year: u64) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

fn months(year: u64) -> [u64; 12] {
    let february = 28 + u64::from(is_leap(year));
    [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
}

/// `20261231T235959Z`
pub fn stamp(ms: u64) -> String {
    let seconds = ms / 1000;
    let (mut days, rest) = (seconds / 86_400, seconds % 86_400);
    let mut year = 1970;
    while days >= 365 + u64::from(is_leap(year)) {
        days -= 365 + u64::from(is_leap(year));
        year += 1;
    }
    let mut month = 1;
    for length in months(year) {
        if days < length {
            break;
        }
        days -= length;
        month += 1;
    }
    let (day, hour, minute) = (days + 1, rest / 3600, rest / 60 % 60);
    format!(
        "{year:04}{month:02}{day:02}T{hour:02}{minute:02}{:02}Z",
        rest % 60
    )
}

/// Whether [`stamp`] can have made this.
pub fn is_stamp(text: &str) -> bool {
    let is_shaped = text.len() == 16
        && text.bytes().enumerate().all(|(n, b)| match n {
            8 => b == b'T',
            15 => b == b'Z',
            _ => b.is_ascii_digit(),
        });
    if !is_shaped {
        return false;
    }
    let number = |from: usize, to: usize| text[from..to].parse::<u64>().unwrap_or(u64::MAX);
    let (year, month, day) = (number(0, 4), number(4, 6), number(6, 8));
    year >= 1970
        && (1..=12).contains(&month)
        && (1..=months(year)[month as usize - 1]).contains(&day)
        && number(9, 11) < 24
        && number(11, 13) < 60
        && number(13, 15) < 60
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_sort_and_name_the_right_day() {
        assert_eq!(stamp(0), "19700101T000000Z");
        assert_eq!(stamp(951_782_400_000), "20000229T000000Z");
        assert_eq!(stamp(1_798_761_599_999), "20261231T235959Z");
        assert_eq!(stamp(1_798_761_600_000), "20270101T000000Z");
        assert_eq!(stamp(4_107_542_400_000), "21000301T000000Z");
    }

    #[test]
    fn only_a_real_date_is_a_stamp() {
        for day in 0..60_000 {
            assert!(is_stamp(&stamp(day * 86_400_000 + day * 1000)));
        }
        for wrong in [
            "",
            "20270229T000000Z",
            "20271301T000000Z",
            "20270001T000000Z",
            "20270431T000000Z",
            "20270101T240000Z",
            "20270101T006000Z",
            "20270101T000060Z",
            "20270101T000000",
            "20270101T000000Zx",
            "20270101t000000z",
            "2027010 T000000Z",
            "+0270101T000000Z",
            "kept",
        ] {
            assert!(!is_stamp(wrong), "{wrong}");
        }
        assert!(is_stamp("20280229T235959Z"));
    }

    #[test]
    fn one_process_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let first = lock(dir.path()).unwrap();
        assert!(lock(dir.path()).unwrap_err().contains("in use"));
        drop(first);
        lock(dir.path()).unwrap();
    }
}
