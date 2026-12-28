//! Replaces a file whole: written beside it, given its owner and mode, on disk, then renamed
//! over it. Every file this program rewrites goes through here.

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, fchown};
use std::path::{Path, PathBuf};

/// Who a replaced file ends up belonging to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Owner {
    /// The account this program runs as.
    Writer,
    /// This user and group, which only root can give a file to.
    Set { uid: u32, gid: u32 },
}

impl Owner {
    /// Root and its group, for what the boot service runs or reads its settings from.
    pub(crate) const ROOT: Self = Self::Set { uid: 0, gid: 0 };
}

/// Puts `contents` at `path` with exactly this mode and owner. Until it succeeds, whatever was
/// at `path` stays as it was. The folder has to exist.
///
/// What breaks if you change it, step by step:
/// - Rewritten in place, a list update already running reads the new script from where it had
///   got to in the old one, macOS kills any program started from a rewritten executable, and
///   a crash or a full disk leaves half a list: domains that were allowed stop loading.
/// - The staging file is removed and created anew, never opened: one left behind keeps its old
///   permissions, and a link planted there would have this write wherever it points.
/// - It starts readable by its owner only and is opened up last, by the open file and not by
///   its name, so it is never writable by others even for a moment and the shell's umask does
///   not matter.
/// - Without the sync, a power cut after the rename can leave an empty file in place of the
///   old one.
pub(crate) fn replace_file(
    path: &Path,
    mut contents: impl Read,
    mode: u32,
    owner: Owner,
) -> io::Result<()> {
    let staged = staged_path(path);
    remove_if_present(&staged)?;
    let written =
        write_new(&staged, &mut contents, mode, owner).and_then(|()| fs::rename(&staged, path));
    if written.is_err() {
        // Half a program or list is no use to anyone, and on a full disk it is in the way.
        let _ = fs::remove_file(&staged);
    }
    written
}

/// Where a file is written before it replaces `path`: the same folder, so the rename is
/// atomic. Only a run cut short leaves one behind.
pub(crate) fn staged_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".phylode-new");
    path.with_file_name(name)
}

/// Removes a file; one that is not there is fine.
pub(crate) fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn write_new(path: &Path, contents: &mut impl Read, mode: u32, owner: Owner) -> io::Result<()> {
    let mut file: File = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    io::copy(contents, &mut file)?;
    if let Owner::Set { uid, gid } = owner {
        fchown(&file, Some(uid), Some(gid))?;
    }
    file.set_permissions(Permissions::from_mode(mode))?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, symlink};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("phylode-replace-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Should change: the file has the new contents, exactly the mode asked for and a new
    /// inode, and nothing is left beside it.
    /// Should not change: a reader that had the old file open still reads the old contents.
    #[test]
    fn a_file_is_replaced_whole_and_an_open_reader_keeps_the_old_one() {
        let dir = temp_dir("whole");
        let path = dir.join("list.txt");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o666)).unwrap();
        let before = fs::metadata(&path).unwrap().ino();
        let mut reader = File::open(&path).unwrap();

        replace_file(&path, "new".as_bytes(), 0o644, Owner::Writer).unwrap();

        let after = fs::metadata(&path).unwrap();
        assert_eq!(after.permissions().mode() & 0o7777, 0o644);
        assert_ne!(after.ino(), before);
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        let mut old = String::new();
        reader.read_to_string(&mut old).unwrap();
        assert_eq!(old, "old");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Should change: a link planted where the staging file goes is replaced, not followed.
    /// Should not change: the file it pointed at.
    #[test]
    fn a_planted_link_is_not_written_through() {
        let dir = temp_dir("link");
        let path = dir.join("list.txt");
        let victim = dir.join("victim");
        fs::write(&victim, "untouched").unwrap();
        symlink(&victim, staged_path(&path)).unwrap();

        replace_file(&path, "new".as_bytes(), 0o644, Owner::Writer).unwrap();

        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
        assert!(!fs::symlink_metadata(&path).unwrap().is_symlink());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Should change: contents that fail halfway leave nothing beside the file.
    /// Should not change: the file already there.
    #[test]
    fn a_failed_write_leaves_the_old_file_and_nothing_else() {
        struct FailsHalfway(bool);
        impl Read for FailsHalfway {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                if std::mem::replace(&mut self.0, true) {
                    return Err(io::Error::other("the disk went away"));
                }
                buffer[0] = b'x';
                Ok(1)
            }
        }
        let dir = temp_dir("failed");
        let path = dir.join("list.txt");
        fs::write(&path, "old").unwrap();

        assert!(replace_file(&path, FailsHalfway(false), 0o644, Owner::Writer).is_err());

        assert_eq!(fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }
}
