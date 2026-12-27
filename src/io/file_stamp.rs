use std::{fs, io, time::SystemTime};

/// A missing snapshot is stale. Other I/O errors leave its identity unknown.
#[cfg(any(
    test,
    feature = "mbtiles",
    feature = "duckdb",
    feature = "parquet-archive",
    feature = "raster"
))]
pub(crate) fn verify_snapshot<T: PartialEq>(
    current: io::Result<T>,
    expected: &T,
    source: &str,
) -> crate::error::MaptileResult<()> {
    match current {
        Ok(value) if &value == expected => Ok(()),
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Err(crate::error::MaptileError::VersionChanged(source.into())),
    }
}

/// Identity captured before opening a reader that uses an immutable local file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileStamp {
    len: u64,
    pub(crate) modified: SystemTime,
    #[cfg(unix)]
    id: (u64, u64),
    #[cfg(windows)]
    id: (u64, [u8; 16]),
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(windows)]
    changed: i64,
}

impl FileStamp {
    #[cfg(any(
        feature = "pmtiles",
        feature = "mbtiles",
        feature = "duckdb",
        feature = "parquet-archive",
        feature = "agtiff"
    ))]
    pub(crate) fn read(path: &std::path::Path) -> io::Result<Self> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;

            let file = fs::OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .open(path)?;
            Self::from_file(&file)
        }
        #[cfg(not(windows))]
        Self::from_metadata(&fs::metadata(path)?)
    }

    #[cfg(all(not(windows), any(feature = "pmtiles", feature = "parquet-archive")))]
    pub(crate) fn from_file(file: &fs::File) -> io::Result<Self> {
        Self::from_metadata(&file.metadata()?)
    }

    #[cfg(feature = "pmtiles")]
    pub(crate) fn matches_open_file(
        &self,
        file: &fs::File,
        path: &std::path::Path,
    ) -> io::Result<bool> {
        let current = Self::from_file(file)?;
        if current == *self {
            return Ok(true);
        }
        if current.id != self.id || current.len != self.len || current.modified != self.modified {
            return Ok(false);
        }
        // Replacing the named file can change the old handle's ctime without changing its bytes.
        match Self::read(path) {
            Ok(named) => Ok(named.id != current.id),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        }
    }

    #[cfg(not(windows))]
    fn from_metadata(meta: &fs::Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        Ok(Self {
            len: meta.len(),
            modified: meta.modified()?,
            #[cfg(unix)]
            id: (meta.dev(), meta.ino()),
            #[cfg(unix)]
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    #[cfg(windows)]
    pub(crate) fn from_file(file: &fs::File) -> io::Result<Self> {
        use std::mem::size_of;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_BASIC_INFO, FILE_ID_INFO, FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx,
        };

        let meta = file.metadata()?;
        let handle = file.as_raw_handle();
        let mut file_id = FILE_ID_INFO::default();
        let mut basic = FILE_BASIC_INFO::default();
        // SAFETY: the open handle outlives both calls and each buffer matches its information class.
        unsafe {
            if GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&raw mut file_id).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            ) == 0
                || GetFileInformationByHandleEx(
                    handle,
                    FileBasicInfo,
                    (&raw mut basic).cast(),
                    size_of::<FILE_BASIC_INFO>() as u32,
                ) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Self {
            len: meta.len(),
            modified: meta.modified()?,
            id: (file_id.VolumeSerialNumber, file_id.FileId.Identifier),
            changed: basic.ChangeTime,
        })
    }

    #[cfg(feature = "mbtiles")]
    pub(crate) fn len(&self) -> u64 {
        self.len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{ErrorKind, MaptileError};

    #[test]
    fn snapshot_checks_preserve_io_causes_and_retry_classification() {
        for (kind, category, retryable) in [
            (io::ErrorKind::PermissionDenied, ErrorKind::Backend, false),
            (io::ErrorKind::TimedOut, ErrorKind::Deadline, true),
        ] {
            let err = verify_snapshot(Err(io::Error::new(kind, "metadata probe")), &1, "archive")
                .unwrap_err();
            assert_eq!(err.kind(), category);
            assert_eq!(err.is_retryable(), retryable);
            let MaptileError::Io(cause) = err else {
                panic!("expected an I/O error");
            };
            assert_eq!(cause.kind(), kind);
            assert_eq!(cause.to_string(), "metadata probe");
        }
    }
}
