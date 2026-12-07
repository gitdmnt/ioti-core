//! What file systems do differently: symbolic links, permissions, owners, hard links, copy-on-write copies.

use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};

pub use file_id::FileId;

/// `std::fs::canonicalize` without the `\\?\` prefix Windows adds, which git, bash and most programs do not take
/// (the `dunce` crate).
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    dunce::canonicalize(path)
}

/// Makes the symbolic link `link` to `target` (relative targets count from `link`'s directory). Windows asks
/// whether the target is a directory, and refuses without Developer Mode or administrator rights
/// ([`symlinks_allowed`]).
pub fn symlink(target: impl AsRef<Path>, link: impl AsRef<Path>) -> io::Result<()> {
    imp::symlink(target.as_ref(), link.as_ref())
}

/// Whether this process may make symbolic links in `dir` (tests of links skip themselves where it may not).
pub fn symlinks_allowed(dir: &Path) -> bool {
    let (target, link) = (dir.join(".symlink-probe"), dir.join(".symlink-probe-link"));
    let ok = std::fs::write(&target, "").is_ok() && symlink(&target, &link).is_ok();
    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_file(&target);
    ok
}

/// Makes the file a new one is opened as readable and writable by its owner only (mode 600). On Windows a new
/// file takes the access list of its directory, which for the user's profile is the user alone.
pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    imp::private(options)
}

/// Leaves the file to its owner only (mode 600). Nothing on Windows, see [`private`].
pub fn set_private(path: impl AsRef<Path>) -> io::Result<()> {
    imp::set_mode(path.as_ref(), 0o600)
}

/// Lets the file be run (mode 755). Nothing on Windows, where the name's extension decides.
pub fn set_executable(path: impl AsRef<Path>) -> io::Result<()> {
    imp::set_mode(path.as_ref(), 0o755)
}

/// The Unix permission bits of the file; None where files have none (Windows).
pub fn mode(metadata: &Metadata) -> Option<u32> {
    imp::mode(metadata)
}

/// Whether the file is its owner's alone: owned by the user this process runs as, and (Unix) with no permission
/// for group or others. On Windows only the owner is checked.
pub fn private_to_user(file: &File) -> io::Result<bool> {
    imp::private_to_user(file)
}

/// Whether `a` and `b` have the same owner.
pub fn same_owner(a: &Path, b: &Path) -> io::Result<bool> {
    imp::same_owner(a, b)
}

/// Whether the file or directory belongs to the user this process runs as. On Windows the Administrators group
/// counts too for an elevated process: it owns what such a process makes. (The owner of the home directory does
/// not tell the user there: it is the system.)
pub fn owned_by_user(path: &Path) -> io::Result<bool> {
    imp::owned_by_user(path)
}

/// How many names (hard links) the file has.
pub fn hard_links(path: &Path) -> io::Result<u64> {
    imp::hard_links(path)
}

/// What tells a file from every other: two paths with the same id are hard links of one file.
pub fn file_id(path: &Path) -> io::Result<FileId> {
    file_id::get_file_id(path)
}

/// The bytes the file takes on disk (less than its length when sparse or compressed).
pub fn allocated(path: &Path, metadata: &Metadata) -> u64 {
    imp::allocated(path, metadata)
}

/// Copies the file or directory tree `src` to `dst` (which must not exist): each file as a copy-on-write clone
/// where the file system has them (APFS, Btrfs, XFS, ReFS; the `reflink-copy` crate), else as a plain copy.
/// Permissions and modification times are kept, symbolic links are copied as links.
pub fn clone_tree(src: &Path, dst: &Path) -> io::Result<()> {
    let md = std::fs::symlink_metadata(src)?;
    if md.is_symlink() {
        return symlink(std::fs::read_link(src)?, dst);
    }
    if md.is_dir() {
        std::fs::create_dir(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            clone_tree(&entry.path(), &dst.join(entry.file_name()))?;
        }
        return std::fs::set_permissions(dst, md.permissions());
    }
    reflink_copy::reflink_or_copy(src, dst)?;
    // A clone may be read-only like its source: the time goes in while it can still be opened.
    let _ = imp::make_writable(dst);
    if let (Ok(f), Ok(at)) = (OpenOptions::new().write(true).open(dst), md.modified()) {
        let _ = f.set_modified(at);
    }
    std::fs::set_permissions(dst, md.permissions())
}

/// Opens the regular file `rel` under `root` for reading, following no symbolic link on the way from `root`
/// (the `cap-std` crate): a link planted under `root` leads nowhere. `rel` must be relative, of plain names only.
pub fn open_beneath(root: &Path, rel: &Path) -> io::Result<File> {
    use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "not a plain relative path");
    let mut names = Vec::new();
    for part in rel.components() {
        match part {
            Component::Normal(name) => names.push(name),
            _ => return Err(invalid()),
        }
    }
    let file_name = names.pop().ok_or_else(invalid)?;
    let mut dir = cap_std::fs::Dir::open_ambient_dir(root, cap_std::ambient_authority())?;
    for name in names {
        dir = dir.open_dir_nofollow(name)?;
    }
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    imp::nonblocking(&mut options);
    let file = dir.open_with(file_name, &options)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file.into_std())
}

#[cfg(unix)]
mod imp {
    use std::fs::{File, Metadata, OpenOptions, Permissions};
    use std::io;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::Path;

    pub fn symlink(target: &Path, link: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
        options.mode(0o600)
    }

    pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
        std::fs::set_permissions(path, Permissions::from_mode(mode))
    }

    pub fn mode(metadata: &Metadata) -> Option<u32> {
        Some(metadata.permissions().mode() & 0o7777)
    }

    pub fn make_writable(path: &Path) -> io::Result<()> {
        let mode = std::fs::metadata(path)?.permissions().mode();
        set_mode(path, mode | 0o200)
    }

    pub fn private_to_user(file: &File) -> io::Result<bool> {
        let md = file.metadata()?;
        Ok(md.uid() == unsafe { libc::geteuid() } && md.mode() & 0o077 == 0)
    }

    pub fn same_owner(a: &Path, b: &Path) -> io::Result<bool> {
        Ok(std::fs::metadata(a)?.uid() == std::fs::metadata(b)?.uid())
    }

    pub fn owned_by_user(path: &Path) -> io::Result<bool> {
        Ok(std::fs::metadata(path)?.uid() == unsafe { libc::geteuid() })
    }

    pub fn hard_links(path: &Path) -> io::Result<u64> {
        Ok(std::fs::symlink_metadata(path)?.nlink())
    }

    pub fn allocated(_path: &Path, metadata: &Metadata) -> u64 {
        metadata.blocks() * 512
    }

    /// A fifo planted in place of the file must not hold the open.
    pub fn nonblocking(options: &mut cap_std::fs::OpenOptions) {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
}

#[cfg(windows)]
mod imp {
    use std::fs::{File, Metadata, OpenOptions};
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{
        GetNamedSecurityInfoW, GetSecurityInfo, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{
        EqualSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        TOKEN_QUERY, TokenOwner, TokenUser,
    };
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetCompressedFileSizeW, GetFileInformationByHandle,
        INVALID_FILE_SIZE,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::HSTRING;

    pub fn symlink(target: &Path, link: &Path) -> io::Result<()> {
        let from_link = link.parent().unwrap_or(Path::new("")).join(target);
        if from_link.is_dir() {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }

    pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
        options
    }

    pub fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
        Ok(())
    }

    pub fn mode(_metadata: &Metadata) -> Option<u32> {
        None
    }

    pub fn make_writable(path: &Path) -> io::Result<()> {
        let mut permissions = std::fs::metadata(path)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions)
    }

    /// A security descriptor the system allocated, and the owner's SID inside it.
    struct Owner {
        descriptor: PSECURITY_DESCRIPTOR,
        sid: PSID,
    }

    impl Drop for Owner {
        fn drop(&mut self) {
            unsafe { LocalFree(Some(HLOCAL(self.descriptor.0))) };
        }
    }

    fn owner_of_path(path: &Path) -> io::Result<Owner> {
        let mut owner = Owner {
            descriptor: PSECURITY_DESCRIPTOR::default(),
            sid: PSID::default(),
        };
        unsafe {
            GetNamedSecurityInfoW(
                &HSTRING::from(path.as_os_str()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                Some(&mut owner.sid),
                None,
                None,
                None,
                &mut owner.descriptor,
            )
        }
        .ok()?;
        Ok(owner)
    }

    fn owner_of_file(file: &File) -> io::Result<Owner> {
        let mut owner = Owner {
            descriptor: PSECURITY_DESCRIPTOR::default(),
            sid: PSID::default(),
        };
        unsafe {
            GetSecurityInfo(
                HANDLE(file.as_raw_handle()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                Some(&mut owner.sid),
                None,
                None,
                None,
                Some(&mut owner.descriptor),
            )
        }
        .ok()?;
        Ok(owner)
    }

    /// Whether `sid` is the user of this process, or the owner this process gives the files it makes (the
    /// Administrators group for an elevated process).
    fn is_own(sid: PSID) -> io::Result<bool> {
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }?;
        let own = [TokenUser, TokenOwner]
            .into_iter()
            .try_fold(false, |own, class| {
                // TOKEN_USER or TOKEN_OWNER, which both start with the pointer to their SID, and that SID,
                // which is at most 68 bytes.
                let mut buf = [0u64; 32];
                let mut len = 0;
                unsafe {
                    GetTokenInformation(
                        token,
                        class,
                        Some(buf.as_mut_ptr().cast()),
                        std::mem::size_of_val(&buf) as u32,
                        &mut len,
                    )
                }?;
                let of_token = unsafe { *buf.as_ptr().cast::<PSID>() };
                io::Result::Ok(own || unsafe { EqualSid(sid, of_token) }.is_ok())
            });
        let _ = unsafe { CloseHandle(token) };
        own
    }

    pub fn private_to_user(file: &File) -> io::Result<bool> {
        is_own(owner_of_file(file)?.sid)
    }

    pub fn owned_by_user(path: &Path) -> io::Result<bool> {
        is_own(owner_of_path(path)?.sid)
    }

    pub fn same_owner(a: &Path, b: &Path) -> io::Result<bool> {
        let (a, b) = (owner_of_path(a)?, owner_of_path(b)?);
        Ok(unsafe { EqualSid(a.sid, b.sid) }.is_ok())
    }

    pub fn hard_links(path: &Path) -> io::Result<u64> {
        let file = File::open(path)?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }?;
        Ok(info.nNumberOfLinks.into())
    }

    pub fn allocated(path: &Path, metadata: &Metadata) -> u64 {
        let mut high = 0u32;
        let low =
            unsafe { GetCompressedFileSizeW(&HSTRING::from(path.as_os_str()), Some(&mut high)) };
        if low == INVALID_FILE_SIZE && io::Error::last_os_error().raw_os_error() != Some(0) {
            return metadata.len();
        }
        (u64::from(high) << 32) | u64::from(low)
    }

    pub fn nonblocking(_options: &mut cap_std::fs::OpenOptions) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_beneath_reads_files_and_refuses_links_and_ways_out() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/note"), "inside").unwrap();
        std::fs::write(dir.path().join("secret"), "outside").unwrap();
        let read =
            |rel: &str| open_beneath(&root, Path::new(rel)).and_then(std::io::read_to_string);
        assert_eq!(read("sub/note").unwrap(), "inside");
        assert!(read("../secret").is_err());
        assert!(read("sub").is_err());
        assert!(read("").is_err());
        if symlinks_allowed(dir.path()) {
            symlink(dir.path().join("secret"), root.join("link")).unwrap();
            symlink(root.join("sub/note"), root.join("inner")).unwrap();
            symlink(root.join("sub"), root.join("dir")).unwrap();
            assert!(read("link").is_err());
            assert!(read("inner").is_err());
            assert!(read("dir/note").is_err());
        }
    }

    #[test]
    fn clone_tree_keeps_contents_times_and_links() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        std::fs::create_dir_all(src.join("a/b")).unwrap();
        std::fs::write(src.join("a/b/f"), "data").unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        File::options()
            .write(true)
            .open(src.join("a/b/f"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let links = symlinks_allowed(dir.path());
        if links {
            symlink("b/f", src.join("a/link")).unwrap();
        }
        clone_tree(&src, &dst).unwrap();
        assert_eq!(std::fs::read_to_string(dst.join("a/b/f")).unwrap(), "data");
        assert_eq!(
            std::fs::metadata(dst.join("a/b/f"))
                .unwrap()
                .modified()
                .unwrap(),
            old
        );
        if links {
            assert_eq!(
                std::fs::read_link(dst.join("a/link")).unwrap(),
                Path::new("b/f")
            );
        }
        assert!(clone_tree(&src, &dst).is_err());
    }

    #[test]
    fn hard_links_share_an_id_and_owners_match() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, c) = (
            dir.path().join("a"),
            dir.path().join("b"),
            dir.path().join("c"),
        );
        std::fs::write(&a, "x").unwrap();
        std::fs::write(&c, "x").unwrap();
        assert_eq!(hard_links(&a).unwrap(), 1);
        std::fs::hard_link(&a, &b).unwrap();
        assert_eq!(hard_links(&a).unwrap(), 2);
        assert_eq!(file_id(&a).unwrap(), file_id(&b).unwrap());
        assert_ne!(file_id(&a).unwrap(), file_id(&c).unwrap());
        assert!(same_owner(&a, &c).unwrap());
        assert!(owned_by_user(&a).unwrap() && owned_by_user(dir.path()).unwrap());
        set_private(&a).unwrap();
        assert!(private_to_user(&File::open(&a).unwrap()).unwrap());
        assert!(matches!(mode(&a.metadata().unwrap()), None | Some(0o600)));
    }
}
