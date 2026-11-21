//! `wasi:filesystem`.

use super::Call;
use super::io::{Failure, Input, Output};
use super::wasi::clocks::wall_clock::Datetime;
use super::wasi::filesystem::types::{
    Advice, DescriptorFlags, DescriptorStat, DescriptorType, DirectoryEntry, ErrorCode,
    MetadataHashValue, NewTimestamp, OpenFlags, PathFlags,
};
use super::wasi::filesystem::{preopens, types};
use crate::resource::fs::{self, Kind, Open, Reader, Stat, Writer};
use crate::resource::{Error, clock};
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;
use wasmtime::Result;
use wasmtime::component::Resource;

/// A `descriptor`: an open file or directory.
pub struct Descriptor(fs::Descriptor);

/// How many files and directories a guest can have open, as many as a
/// preview 1 guest can. Far below what the runtime lets a guest hold of
/// everything together, where it stops the guest instead of refusing it.
const OPEN_FILES_LIMIT: usize = 4096;

/// A `directory-entry-stream`: the entries a directory had when it was
/// asked, those not handed out yet.
pub struct Listing(VecDeque<DirectoryEntry>);

/// The most a single read gives, whatever the guest asks for.
const CHUNK: u64 = 1 << 20;

impl From<Error> for ErrorCode {
    fn from(error: Error) -> Self {
        match error {
            Error::Io | Error::NoEntropy | Error::NoNetwork => ErrorCode::Io,
            Error::NotFound => ErrorCode::NoEntry,
            Error::Exists => ErrorCode::Exist,
            Error::NotDirectory => ErrorCode::NotDirectory,
            Error::IsDirectory => ErrorCode::IsDirectory,
            Error::NotEmpty => ErrorCode::NotEmpty,
            Error::Invalid => ErrorCode::Invalid,
            Error::NoSpace => ErrorCode::InsufficientSpace,
            Error::WouldBlock => ErrorCode::WouldBlock,
            Error::Closed => ErrorCode::Pipe,
            Error::TooLarge => ErrorCode::MessageSize,
        }
    }
}

fn kind(kind: Kind) -> DescriptorType {
    match kind {
        Kind::File => DescriptorType::RegularFile,
        Kind::Directory => DescriptorType::Directory,
    }
}

fn describe(stat: Stat) -> DescriptorStat {
    // The one time a file has: when it was last written.
    let time = Some(Datetime {
        seconds: stat.modified / 1_000_000_000,
        nanoseconds: (stat.modified % 1_000_000_000) as u32,
    });
    DescriptorStat {
        type_: kind(stat.kind),
        link_count: 1,
        size: stat.size,
        data_access_timestamp: time,
        data_modification_timestamp: time,
        status_change_timestamp: time,
    }
}

/// The modification time a call that sets a file's times asks for, in
/// nanoseconds since the epoch, if it asks for one.
fn new_modified(time: NewTimestamp) -> Option<u64> {
    match time {
        NewTimestamp::NoChange => None,
        NewTimestamp::Now => Some(clock::realtime()),
        NewTimestamp::Timestamp(time) => Some(
            time.seconds
                .saturating_mul(1_000_000_000)
                .saturating_add(time.nanoseconds.into()),
        ),
    }
}

fn hash(stat: Stat) -> MetadataHashValue {
    MetadataHashValue {
        lower: stat.id,
        upper: stat.modified,
    }
}

impl Call<'_> {
    fn file(&self, descriptor: &Resource<Descriptor>) -> Result<&fs::Descriptor> {
        Ok(&self.table.get(descriptor)?.0)
    }
}

type Outcome<T> = Result<core::result::Result<T, ErrorCode>>;

impl types::Host for Call<'_> {
    fn filesystem_error_code(&mut self, error: Resource<Failure>) -> Result<Option<ErrorCode>> {
        Ok(Some(self.table.get(&error)?.0.into()))
    }
}

impl types::HostDescriptor for Call<'_> {
    fn read_via_stream(
        &mut self,
        file: Resource<Descriptor>,
        offset: u64,
    ) -> Outcome<Resource<Input>> {
        let file = self.file(&file)?.clone();
        if file.stat().kind == Kind::Directory {
            return Ok(Err(ErrorCode::IsDirectory));
        }
        let reader = Reader {
            file,
            position: offset,
        };
        Ok(Ok(self.table.push(Input(Arc::new(Mutex::new(reader))))?))
    }

    fn write_via_stream(
        &mut self,
        file: Resource<Descriptor>,
        offset: u64,
    ) -> Outcome<Resource<Output>> {
        let file = self.file(&file)?.clone();
        if file.stat().kind == Kind::Directory {
            return Ok(Err(ErrorCode::IsDirectory));
        }
        let writer = Writer {
            file,
            position: Some(offset),
        };
        Ok(Ok(self.table.push(Output(Arc::new(Mutex::new(writer))))?))
    }

    fn append_via_stream(&mut self, file: Resource<Descriptor>) -> Outcome<Resource<Output>> {
        let file = self.file(&file)?.clone();
        if file.stat().kind == Kind::Directory {
            return Ok(Err(ErrorCode::IsDirectory));
        }
        let writer = Writer {
            file,
            position: None,
        };
        Ok(Ok(self.table.push(Output(Arc::new(Mutex::new(writer))))?))
    }

    // Nothing is ever written anywhere but memory, so there is nothing to
    // sync, and no access pattern to prepare for.
    fn advise(&mut self, file: Resource<Descriptor>, _: u64, _: u64, _: Advice) -> Outcome<()> {
        self.file(&file)?;
        Ok(Ok(()))
    }

    fn sync_data(&mut self, file: Resource<Descriptor>) -> Outcome<()> {
        self.file(&file)?;
        Ok(Ok(()))
    }

    fn sync(&mut self, file: Resource<Descriptor>) -> Outcome<()> {
        self.file(&file)?;
        Ok(Ok(()))
    }

    fn get_flags(&mut self, file: Resource<Descriptor>) -> Outcome<DescriptorFlags> {
        self.file(&file)?;
        // Rights are not what confines a guest here (see PLAN.md: the
        // attached devices are), so every descriptor may do everything.
        Ok(Ok(DescriptorFlags::READ
            | DescriptorFlags::WRITE
            | DescriptorFlags::MUTATE_DIRECTORY))
    }

    fn get_type(&mut self, file: Resource<Descriptor>) -> Outcome<DescriptorType> {
        Ok(Ok(kind(self.file(&file)?.stat().kind)))
    }

    fn set_size(&mut self, file: Resource<Descriptor>, size: u64) -> Outcome<()> {
        Ok(self.file(&file)?.set_size(size).map_err(Into::into))
    }

    // Files have one time, when they were last modified, so the access time
    // goes nowhere.
    fn set_times(
        &mut self,
        file: Resource<Descriptor>,
        _: NewTimestamp,
        modified: NewTimestamp,
    ) -> Outcome<()> {
        let file = self.file(&file)?;
        if let Some(modified) = new_modified(modified) {
            file.set_modified(modified);
        }
        Ok(Ok(()))
    }

    fn set_times_at(
        &mut self,
        directory: Resource<Descriptor>,
        _: PathFlags,
        path: String,
        _: NewTimestamp,
        modified: NewTimestamp,
    ) -> Outcome<()> {
        let directory = self.file(&directory)?;
        Ok(match new_modified(modified) {
            Some(modified) => directory.set_modified_at(&path, modified),
            // Still an error if nothing is there.
            None => directory.stat_at(&path).map(|_| ()),
        }
        .map_err(Into::into))
    }

    fn read(
        &mut self,
        file: Resource<Descriptor>,
        length: u64,
        offset: u64,
    ) -> Outcome<(Vec<u8>, bool)> {
        let file = self.file(&file)?;
        let mut buffer = alloc::vec![0; length.min(CHUNK) as usize];
        Ok(match file.read_at(offset, &mut buffer) {
            Ok(count) => {
                buffer.truncate(count);
                let ended = offset.saturating_add(count as u64) >= file.stat().size;
                Ok((buffer, ended))
            }
            Err(error) => Err(error.into()),
        })
    }

    fn write(&mut self, file: Resource<Descriptor>, bytes: Vec<u8>, offset: u64) -> Outcome<u64> {
        let written = self.file(&file)?.write_at(Some(offset), &bytes);
        Ok(written.map(|_| bytes.len() as u64).map_err(Into::into))
    }

    fn read_directory(&mut self, directory: Resource<Descriptor>) -> Outcome<Resource<Listing>> {
        let entries = match self.file(&directory)?.entries() {
            Ok(entries) => entries,
            Err(error) => return Ok(Err(error.into())),
        };
        let listing = entries
            .into_iter()
            .map(|(name, stat)| DirectoryEntry {
                type_: kind(stat.kind),
                name,
            })
            .collect();
        Ok(Ok(self.table.push(Listing(listing))?))
    }

    fn create_directory_at(
        &mut self,
        directory: Resource<Descriptor>,
        path: String,
    ) -> Outcome<()> {
        Ok(self
            .file(&directory)?
            .create_directory_at(&path)
            .map_err(Into::into))
    }

    fn stat(&mut self, file: Resource<Descriptor>) -> Outcome<DescriptorStat> {
        Ok(Ok(describe(self.file(&file)?.stat())))
    }

    fn stat_at(
        &mut self,
        directory: Resource<Descriptor>,
        _: PathFlags,
        path: String,
    ) -> Outcome<DescriptorStat> {
        Ok(self
            .file(&directory)?
            .stat_at(&path)
            .map(describe)
            .map_err(Into::into))
    }

    // There are no links of either kind.
    fn link_at(
        &mut self,
        _: Resource<Descriptor>,
        _: PathFlags,
        _: String,
        _: Resource<Descriptor>,
        _: String,
    ) -> Outcome<()> {
        Ok(Err(ErrorCode::Unsupported))
    }

    fn symlink_at(&mut self, _: Resource<Descriptor>, _: String, _: String) -> Outcome<()> {
        Ok(Err(ErrorCode::Unsupported))
    }

    fn readlink_at(&mut self, directory: Resource<Descriptor>, path: String) -> Outcome<String> {
        // What is there is never a link.
        Ok(match self.file(&directory)?.stat_at(&path) {
            Ok(_) => Err(ErrorCode::Invalid),
            Err(error) => Err(error.into()),
        })
    }

    fn open_at(
        &mut self,
        directory: Resource<Descriptor>,
        _: PathFlags,
        path: String,
        open: OpenFlags,
        _: DescriptorFlags,
    ) -> Outcome<Resource<Descriptor>> {
        let opened = self.file(&directory)?.open_at(
            &path,
            Open {
                create: open.contains(OpenFlags::CREATE),
                exclusive: open.contains(OpenFlags::EXCLUSIVE),
                truncate: open.contains(OpenFlags::TRUNCATE),
                directory: open.contains(OpenFlags::DIRECTORY),
            },
        );
        Ok(match opened {
            // The interface has no word for "too many open files".
            Ok(_) if self.open_files >= OPEN_FILES_LIMIT => Err(ErrorCode::InsufficientMemory),
            Ok(opened) => {
                self.open_files += 1;
                Ok(self.table.push(Descriptor(opened))?)
            }
            Err(error) => Err(error.into()),
        })
    }

    fn remove_directory_at(
        &mut self,
        directory: Resource<Descriptor>,
        path: String,
    ) -> Outcome<()> {
        Ok(self
            .file(&directory)?
            .remove_at(&path, true)
            .map_err(Into::into))
    }

    fn unlink_file_at(&mut self, directory: Resource<Descriptor>, path: String) -> Outcome<()> {
        Ok(self
            .file(&directory)?
            .remove_at(&path, false)
            .map_err(Into::into))
    }

    fn rename_at(
        &mut self,
        from_directory: Resource<Descriptor>,
        from: String,
        to_directory: Resource<Descriptor>,
        to: String,
    ) -> Outcome<()> {
        let to_directory = self.file(&to_directory)?;
        let renamed = self
            .file(&from_directory)?
            .rename_at(&from, to_directory, &to);
        Ok(renamed.map_err(Into::into))
    }

    fn is_same_object(
        &mut self,
        one: Resource<Descriptor>,
        other: Resource<Descriptor>,
    ) -> Result<bool> {
        Ok(self.file(&one)?.stat().id == self.file(&other)?.stat().id)
    }

    fn metadata_hash(&mut self, file: Resource<Descriptor>) -> Outcome<MetadataHashValue> {
        Ok(Ok(hash(self.file(&file)?.stat())))
    }

    fn metadata_hash_at(
        &mut self,
        directory: Resource<Descriptor>,
        _: PathFlags,
        path: String,
    ) -> Outcome<MetadataHashValue> {
        Ok(self
            .file(&directory)?
            .stat_at(&path)
            .map(hash)
            .map_err(Into::into))
    }

    fn drop(&mut self, file: Resource<Descriptor>) -> Result<()> {
        self.table.delete(file)?;
        self.open_files = self.open_files.saturating_sub(1);
        Ok(())
    }
}

impl types::HostDirectoryEntryStream for Call<'_> {
    fn read_directory_entry(
        &mut self,
        listing: Resource<Listing>,
    ) -> Outcome<Option<DirectoryEntry>> {
        Ok(Ok(self.table.get_mut(&listing)?.0.pop_front()))
    }

    fn drop(&mut self, listing: Resource<Listing>) -> Result<()> {
        self.table.delete(listing)?;
        Ok(())
    }
}

impl preopens::Host for Call<'_> {
    fn get_directories(&mut self) -> Result<Vec<(Resource<Descriptor>, String)>> {
        let root = Descriptor(self.files.root());
        self.open_files += 1;
        Ok(alloc::vec![(self.table.push(root)?, "/".into())])
    }
}
