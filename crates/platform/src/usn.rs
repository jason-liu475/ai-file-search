//! Read-only access to a local NTFS change journal. No journal or privilege setup.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, Prefix};
use std::ptr;

use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, GetDriveTypeW,
    GetFileInformationByHandle, GetFinalPathNameByHandleW, GetVolumeInformationW,
    GetVolumeNameForVolumeMountPointW, VOLUME_NAME_GUID,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL, FSCTL_READ_USN_JOURNAL,
    READ_USN_JOURNAL_DATA_V1, USN_JOURNAL_DATA_V1, USN_JOURNAL_DATA_V2,
};
use windows_sys::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOVABLE};

mod records;
#[cfg(test)]
mod tests;

const PAGE_BYTES: usize = 64 * 1024;
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_READS: usize = 1024;

/// File reference and metadata from a single handle. Times are raw Windows FILETIMEs.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Identity {
    pub volume: u32,
    pub id: u64,
    pub modified: u64,
    pub size: u64,
    pub links: u32,
}

/// The valid journal window for one journal instance.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct State {
    pub id: u64,
    pub first: i64,
    pub next: i64,
}

/// A V2 change. The non-NUL-terminated name borrows the native read buffer.
#[derive(Clone, Copy)]
pub struct Record<'a> {
    pub file: u64,
    pub parent: u64,
    pub reason: u32,
    pub directory: bool,
    /// Empty when the unprivileged reader omits the name.
    pub name: &'a [u16],
}

/// An open volume, not a filter on the directory passed to [`Journal::open`].
pub struct Journal(File, u32);

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn unsupported(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}

fn io_size<T: ?Sized>(value: &T) -> io::Result<u32> {
    u32::try_from(size_of_val(value)).map_err(|_| invalid("USN buffer size overflow"))
}

fn open_entry(path: &Path) -> io::Result<(File, BY_HANDLE_FILE_INFORMATION)> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the open handle remains live and info is a writable native structure.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(unsupported("reparse point has no supported identity"));
    }
    Ok((file, info))
}

/// Reads the file or directory's V2-compatible file reference and metadata.
///
/// # Errors
///
/// Returns an error for a reparse point or when the entry cannot be opened or queried.
pub fn identity(path: &Path) -> io::Result<Identity> {
    let (_, info) = open_entry(path)?;
    let pair = |high: u32, low: u32| u64::from(high) << 32 | u64::from(low);
    let time = info.ftLastWriteTime;
    Ok(Identity {
        volume: info.dwVolumeSerialNumber,
        id: pair(info.nFileIndexHigh, info.nFileIndexLow),
        modified: pair(time.dwHighDateTime, time.dwLowDateTime),
        size: pair(info.nFileSizeHigh, info.nFileSizeLow),
        links: info.nNumberOfLinks,
    })
}

fn drive_root(root: &Path) -> io::Result<[u16; 4]> {
    if root.is_absolute()
        && let Some(Component::Prefix(prefix)) = root.components().next()
        && let Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) = prefix.kind()
        && letter.is_ascii_alphabetic()
    {
        return Ok([letter.into(), b':'.into(), b'\\'.into(), 0]);
    }
    Err(unsupported("expected an absolute local drive path"))
}

fn volume_root(drive: &[u16; 4], directory: &File) -> io::Result<[u16; 50]> {
    // Compare GUIDs, not just serial numbers: a mount below X:\ can change volumes.
    let mut guid = [0_u16; 50]; // \\?\Volume{GUID}\ and NUL
    // SAFETY: drive is a terminated drive root and guid has room for the full result.
    if unsafe { GetVolumeNameForVolumeMountPointW(drive.as_ptr(), guid.as_mut_ptr(), 50) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut resolved = vec![0_u16; 32_768];
    // SAFETY: directory is live and the output capacity is in UTF-16 units.
    let length = unsafe {
        GetFinalPathNameByHandleW(
            directory.as_raw_handle(),
            resolved.as_mut_ptr(),
            32_768,
            VOLUME_NAME_GUID,
        )
    } as usize;
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    if guid[48] != b'\\'.into()
        || guid[49] != 0
        || length >= resolved.len()
        || !resolved[..length].starts_with(&guid[..49])
    {
        return Err(unsupported("directory volume does not match its drive"));
    }
    Ok(guid)
}

fn verify_ntfs(guid: &[u16; 50], expected: u32) -> io::Result<()> {
    let mut serial = 0;
    let mut fs = [0_u16; 261];
    // SAFETY: guid is a terminated volume root. Only serial and fs are writable.
    if unsafe {
        GetVolumeInformationW(
            guid.as_ptr(),
            ptr::null_mut(),
            0,
            &raw mut serial,
            ptr::null_mut(),
            ptr::null_mut(),
            fs.as_mut_ptr(),
            261,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if serial != expected || !fs[..5].iter().copied().eq("NTFS\0".encode_utf16()) {
        return Err(unsupported("expected the directory's NTFS volume"));
    }
    Ok(())
}

impl Journal {
    /// Opens the local NTFS volume containing the root directory for reading only.
    ///
    /// # Errors
    ///
    /// Rejects non-local drives, reparse roots, mismatched mounts and unverified volumes.
    /// If volume access is denied, tries the unprivileged reader on the verified
    /// volume root. Other native errors are returned unchanged.
    pub fn open(root: &Path) -> io::Result<Self> {
        let root = std::path::absolute(root)?;
        let drive = drive_root(&root)?;
        // SAFETY: drive_root supplied a NUL-terminated drive path.
        if !matches!(
            unsafe { GetDriveTypeW(drive.as_ptr()) },
            DRIVE_FIXED | DRIVE_REMOVABLE
        ) {
            return Err(unsupported("not a local disk"));
        }
        let (directory, info) = open_entry(&root)?;
        if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        let guid = volume_root(&drive, &directory)?;
        verify_ntfs(&guid, info.dwVolumeSerialNumber)?;
        // Remove the trailing slash to open that exact volume, not its root directory.
        // Zero desired access opens a direct device that cannot service NTFS FSCTLs.
        match File::open(OsString::from_wide(&guid[..48])) {
            Ok(volume) => Ok(Self(volume, FSCTL_READ_USN_JOURNAL)),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                let (root, _) = open_entry(Path::new(&OsString::from_wide(&guid[..49])))?;
                Ok(Self(root, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL))
            }
            Err(error) => Err(error),
        }
    }

    /// Whether this handle uses the unprivileged reader, which can omit names.
    #[must_use]
    pub fn redacted(&self) -> bool {
        self.1 == FSCTL_READ_UNPRIVILEGED_USN_JOURNAL
    }

    /// Queries the journal's current identifier and usable USN range.
    ///
    /// # Errors
    ///
    /// Returns an error for an unavailable journal or incompatible or invalid state.
    pub fn state(&self) -> io::Result<State> {
        let mut data = USN_JOURNAL_DATA_V2::default();
        let mut returned = 0;
        // SAFETY: this synchronous query takes no input. data and returned are live,
        // writable and large enough for the specified output size.
        if unsafe {
            DeviceIoControl(
                self.0.as_raw_handle(),
                FSCTL_QUERY_USN_JOURNAL,
                ptr::null(),
                0,
                (&raw mut data).cast(),
                io_size(&data)?,
                &raw mut returned,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        State::parse(&data, returned as usize)
    }

    /// Visits all reasons on the volume within the fixed interval `[start, end)`.
    /// Discard any partial results on error, including a failed final state check.
    ///
    /// # Errors
    ///
    /// Fails on journal replacement, wrap, invalid input or output, unsupported
    /// records, a read exceeding 32 MiB or 1024 calls, or any I/O or visitor error.
    pub fn read(
        &self,
        id: u64,
        start: i64,
        end: i64,
        visit: impl FnMut(Record<'_>) -> io::Result<()>,
    ) -> io::Result<()> {
        let before = self.state()?;
        before.check(id, start, end)?;
        if start == end {
            return Ok(());
        }
        let cursor = read_pages(
            start,
            end,
            self.redacted(),
            |pos, buf| self.read_page(id, pos, buf),
            visit,
        )?;
        // The last page can include later appends. Validate its continuation
        // too, but never advance the caller's checkpoint past the fixed end.
        let after = self.state()?;
        if after.next < before.next || after.first < before.first {
            return Err(invalid("USN journal bounds regressed"));
        }
        after.check(id, start, cursor)
    }

    fn read_page(&self, id: u64, start: i64, buffer: &mut [u64]) -> io::Result<usize> {
        let request = READ_USN_JOURNAL_DATA_V1 {
            StartUsn: start,
            ReasonMask: u32::MAX,
            ReturnOnlyOnClose: 0,
            Timeout: 0,
            BytesToWaitFor: 0,
            UsnJournalID: id,
            MinMajorVersion: 2,
            MaxMajorVersion: 2,
        };
        let mut returned = 0;
        // SAFETY: the synchronous request borrows the input and aligned output
        // only for this call; buffer is bounded by PAGE_BYTES, expressed in bytes.
        if unsafe {
            DeviceIoControl(
                self.0.as_raw_handle(),
                self.1,
                (&raw const request).cast(),
                io_size(&request)?,
                buffer.as_mut_ptr().cast(),
                io_size(buffer)?,
                &raw mut returned,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(returned as usize)
    }
}

fn read_pages(
    mut cursor: i64,
    end: i64,
    redacted: bool,
    mut fetch: impl FnMut(i64, &mut [u64]) -> io::Result<usize>,
    mut visit: impl FnMut(Record<'_>) -> io::Result<()>,
) -> io::Result<i64> {
    let mut budget = MAX_BYTES;
    let mut buffer = vec![0_u64; PAGE_BYTES / 8];
    for _ in 0..MAX_READS {
        let capacity = budget.min(PAGE_BYTES);
        if capacity < 8 + size_of::<windows_sys::Win32::System::Ioctl::USN_RECORD_V2>() {
            break;
        }
        let bytes = fetch(cursor, &mut buffer[..capacity / 8])?;
        if !bytes.is_multiple_of(8) || bytes > capacity {
            return Err(invalid("invalid USN page size"));
        }
        budget -= bytes;
        cursor = records::parse(&buffer[..bytes / 8], cursor, end, redacted, &mut visit)?;
        if cursor >= end {
            return Ok(cursor);
        }
    }
    Err(invalid("USN read limit reached"))
}

impl State {
    fn parse(data: &USN_JOURNAL_DATA_V2, bytes: usize) -> io::Result<Self> {
        if bytes != size_of::<USN_JOURNAL_DATA_V1>() && bytes != size_of::<USN_JOURNAL_DATA_V2>() {
            return Err(invalid("unexpected USN journal data size"));
        }
        if !(1..=2).contains(&data.MinSupportedMajorVersion)
            || data.MaxSupportedMajorVersion < 2
            || (bytes == size_of::<USN_JOURNAL_DATA_V2>() && data.Flags != 0)
        {
            return Err(unsupported("expected a V2 journal without range tracking"));
        }
        let first = data.FirstUsn.max(data.LowestValidUsn);
        if data.UsnJournalID == 0
            || data.FirstUsn < 0
            || data.LowestValidUsn < 0
            || first > data.NextUsn
            || data.NextUsn > data.MaxUsn
        {
            return Err(invalid("invalid USN journal bounds"));
        }
        Ok(Self {
            id: data.UsnJournalID,
            first,
            next: data.NextUsn,
        })
    }

    fn check(self, id: u64, start: i64, end: i64) -> io::Result<()> {
        if self.id != id || start < self.first || start > end || end > self.next {
            return Err(invalid("USN journal changed or interval unavailable"));
        }
        Ok(())
    }
}
