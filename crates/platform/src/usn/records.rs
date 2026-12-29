use std::io;
use std::mem::{align_of, offset_of, size_of};
use std::slice;

use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
use windows_sys::Win32::System::Ioctl::USN_RECORD_V2;

use super::{Record, invalid, unsupported};

const _: () = assert!(align_of::<u64>() >= align_of::<USN_RECORD_V2>());

/// Each native page starts with the next read cursor, followed by 8-byte-aligned
/// records. USNs can have gaps (e.g. journal page padding).
pub(super) fn parse(
    page: &[u64],
    start: i64,
    end: i64,
    redacted: bool,
    visit: &mut impl FnMut(Record<'_>) -> io::Result<()>,
) -> io::Result<i64> {
    let Some((&continuation, mut words)) = page.split_first() else {
        return Err(invalid("missing USN continuation"));
    };
    let next = continuation.cast_signed();
    if next <= start || words.is_empty() {
        return Err(invalid("USN read made no progress"));
    }
    let mut minimum = start;
    while !words.is_empty() {
        if size_of_val(words) < size_of::<USN_RECORD_V2>() {
            return Err(invalid("short USN record"));
        }
        // SAFETY: the remaining initialized u64 words cover the aligned C header.
        // All bit patterns are valid for its integer fields; no pointers escape.
        let header = unsafe { &*words.as_ptr().cast::<USN_RECORD_V2>() };
        if (header.MajorVersion, header.MinorVersion) != (2, 0) {
            return Err(unsupported("expected USN record version 2.0"));
        }
        let length = header.RecordLength as usize;
        let offset = usize::from(header.FileNameOffset);
        let bytes = usize::from(header.FileNameLength);
        // Redaction removes the name, not the V2 offset or alignment. With
        // zero bytes the same bounds check requires exactly 60 + 4 bytes.
        if length > size_of_val(words)
            || offset != offset_of!(USN_RECORD_V2, FileName)
            || (bytes == 0 && !redacted)
            || bytes > 510
            || !bytes.is_multiple_of(2)
            || (offset + bytes).next_multiple_of(8) != length
        {
            return Err(invalid("invalid USN record or name bounds"));
        }
        if header.Usn < minimum || header.Usn >= next || header.Reason == 0 {
            return Err(invalid("invalid USN record order or reason"));
        }
        minimum = header.Usn + 1; // Strictly below next, so this cannot overflow.
        let (record, rest) = words.split_at(length / 8);
        // SAFETY: the validated even offset and length are within this aligned
        // record, and the callback only borrows the user-mode buffer for this page.
        let name = unsafe {
            slice::from_raw_parts(record.as_ptr().cast::<u16>().add(offset / 2), bytes / 2)
        };
        if name.contains(&0) {
            return Err(invalid("NUL in USN record name"));
        }
        if header.Usn < end {
            visit(Record {
                file: header.FileReferenceNumber,
                parent: header.ParentFileReferenceNumber,
                reason: header.Reason,
                directory: header.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
                name,
            })?;
        }
        words = rest;
    }
    Ok(next)
}
