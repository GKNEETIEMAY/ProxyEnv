use super::{
    frozen::{FrozenFiles, FrozenProfile},
    local_files::{delete_by_handle, FileId, PrivateDirectory},
};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
    time::Instant,
};
use windows::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE},
    Storage::FileSystem::{DELETE, FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE},
};

const FILES: [&str; 3] = ["ssh_config", "known_hosts", "revoked_hosts"];

struct OwnedFile {
    name: &'static str,
    id: FileId,
    reader: Option<File>,
}

#[derive(Debug)]
pub(in super::super) struct PendingCleanup {
    pub(in super::super) name: &'static str,
    pub(super) id: Option<FileId>,
    pub(in super::super) error: io::Error,
}

#[derive(Debug)]
pub(in super::super) struct CreationError {
    pub(super) error: io::Error,
    pub(super) pending: Vec<PendingCleanup>,
    pub(super) released_any: bool,
}

pub(in super::super) struct FrozenResources {
    directory: Option<PrivateDirectory>,
    profile: FrozenProfile,
    files: Vec<OwnedFile>,
    cleanup_deadline: Option<Instant>,
}

impl FrozenResources {
    pub(in super::super) fn create(
        path: &Path,
        profile: FrozenProfile,
    ) -> Result<Self, CreationError> {
        Self::create_with_cleanup_deadline(path, profile, || None)
    }

    pub(super) fn create_with_cleanup_deadline(
        path: &Path,
        profile: FrozenProfile,
        deadline: impl FnOnce() -> Option<Instant>,
    ) -> Result<Self, CreationError> {
        let mut resources = Self::new(path, profile)?;
        if let Err(error) = resources.populate().and_then(|()| resources.validate()) {
            let before = resources.resource_count();
            let (mut pending, released_any) = match deadline() {
                Some(deadline) => resources.close_until(deadline),
                None => {
                    let pending = resources.close();
                    (pending, resources.resource_count() < before)
                }
            };
            resources.push_unremoved_directory(&mut pending);
            resources.cleanup_deadline.get_or_insert_with(Instant::now);
            return Err(CreationError {
                error,
                pending,
                released_any,
            });
        }
        Ok(resources)
    }

    fn new(path: &Path, profile: FrozenProfile) -> Result<Self, CreationError> {
        if !path.to_str().is_some_and(|path| {
            profile.config_path == format!("{}/{}", path.replace('\\', "/"), FILES[0])
        }) {
            return Err(CreationError {
                error: io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "frozen profile directory mismatch",
                ),
                pending: Vec::new(),
                released_any: false,
            });
        }
        let mut created = false;
        let directory =
            PrivateDirectory::open_tracked(path, true, GENERIC_READ.0 | DELETE.0, &mut created)
                .map_err(|error| {
                    let pending = created
                        .then(|| PendingCleanup {
                            name: ".",
                            id: None,
                            error: io::Error::from(error.kind()),
                        })
                        .into_iter()
                        .collect();
                    CreationError {
                        error,
                        pending,
                        released_any: false,
                    }
                })?;
        Ok(Self {
            directory: Some(directory),
            profile,
            files: Vec::new(),
            cleanup_deadline: None,
        })
    }

    fn populate(&mut self) -> io::Result<()> {
        let directory = self.directory.as_ref().ok_or(io::ErrorKind::NotFound)?;
        for (name, bytes) in FILES.into_iter().zip([
            self.profile.config.as_bytes(),
            self.profile.known_hosts.as_bytes(),
            self.profile.revoked_hosts.as_bytes(),
        ]) {
            let mut writer = directory.file(
                name,
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ,
                true,
            )?;
            let id = directory.validate(&writer, false)?;
            self.files.push(OwnedFile {
                name,
                id,
                reader: None,
            });
            writer.write_all(bytes)?;
            writer.sync_all()?;

            // The anchor forbids replacement while the write handle is exchanged for a read handle.
            let anchor = directory.file(
                name,
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                false,
            )?;
            if directory.validate(&anchor, false)? != id {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "frozen anchor replaced",
                ));
            }
            drop(writer);
            let reader = directory.file(name, GENERIC_READ.0, FILE_SHARE_READ, false)?;
            if directory.validate(&reader, false)? != id {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "frozen reader replaced",
                ));
            }
            self.files.last_mut().ok_or(io::ErrorKind::NotFound)?.reader = Some(reader);
        }
        Ok(())
    }

    pub(in super::super) fn checked_profile(&mut self) -> io::Result<&FrozenProfile> {
        self.validate()?;
        Ok(&self.profile)
    }

    pub(in super::super) fn validate(&mut self) -> io::Result<()> {
        let directory = self.directory.as_ref().ok_or(io::ErrorKind::NotFound)?;
        if directory.validate(&directory.directory, true)? != directory.id
            || self.files.len() != FILES.len()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "frozen directory incomplete",
            ));
        }
        let mut bytes = [Vec::new(), Vec::new(), Vec::new()];
        for ((file, output), limit) in self.files.iter_mut().zip(&mut bytes).zip([
            self.profile.config.len(),
            self.profile.known_hosts.len(),
            self.profile.revoked_hosts.len(),
        ]) {
            let reader = file.reader.as_mut().ok_or(io::ErrorKind::NotFound)?;
            if directory.validate(reader, false)? != file.id
                || file.id.volume != directory.id.volume
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "frozen file identity changed",
                ));
            }
            reader.seek(SeekFrom::Start(0))?;
            reader.take((limit + 1) as u64).read_to_end(output)?;
        }
        self.profile
            .check_files(FrozenFiles {
                config: &bytes[0],
                known_hosts: &bytes[1],
                revoked_hosts: &bytes[2],
            })
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frozen profile bytes changed"))
    }

    #[must_use]
    pub(super) fn close_until(&mut self, deadline: Instant) -> (Vec<PendingCleanup>, bool) {
        self.cleanup_deadline = Some(
            self.cleanup_deadline
                .map_or(deadline, |current| current.min(deadline)),
        );
        let before = self.resource_count();
        let pending = self.close();
        let after = self.resource_count();
        (pending, after < before)
    }

    #[must_use]
    pub(in super::super) fn retire_until(
        mut self,
        deadline: Instant,
    ) -> (Vec<PendingCleanup>, bool) {
        let (mut pending, released_any) = self.close_until(deadline);
        self.push_unremoved_directory(&mut pending);
        (pending, released_any)
    }

    #[must_use]
    pub(in super::super) fn retire_unclosed(mut self, kind: io::ErrorKind) -> Vec<PendingCleanup> {
        self.cleanup_deadline = Some(Instant::now());
        let mut pending: Vec<_> = self
            .files
            .iter()
            .map(|entry| PendingCleanup {
                name: entry.name,
                id: Some(entry.id),
                error: io::Error::from(kind),
            })
            .collect();
        if let Some(directory) = &self.directory {
            pending.push(PendingCleanup {
                name: ".",
                id: Some(directory.id),
                error: io::Error::from(kind),
            });
        }
        pending
    }

    fn push_unremoved_directory(&self, pending: &mut Vec<PendingCleanup>) {
        if let Some(directory) = &self.directory {
            if pending.iter().all(|entry| entry.name != ".") {
                let kind = if pending
                    .iter()
                    .any(|entry| entry.error.kind() == io::ErrorKind::TimedOut)
                {
                    io::ErrorKind::TimedOut
                } else {
                    io::ErrorKind::DirectoryNotEmpty
                };
                pending.push(PendingCleanup {
                    name: ".",
                    id: Some(directory.id),
                    error: io::Error::from(kind),
                });
            }
        }
    }

    fn resource_count(&self) -> usize {
        self.files.len() + usize::from(self.directory.is_some())
    }

    #[must_use]
    pub(super) fn close(&mut self) -> Vec<PendingCleanup> {
        let Some(directory) = self.directory.as_ref() else {
            return Vec::new();
        };
        let mut pending = Vec::new();
        let budget = || {
            if self
                .cleanup_deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                Err(io::Error::from(io::ErrorKind::TimedOut))
            } else {
                Ok(())
            }
        };
        self.files.retain_mut(|entry| {
            let removed = budget()
                .and_then(|()| {
                    entry.reader.take();
                    directory.file(
                        entry.name,
                        GENERIC_READ.0 | DELETE.0,
                        FILE_SHARE_MODE(0),
                        false,
                    )
                })
                .and_then(|file| {
                    if directory.validate(&file, false)? != entry.id {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "cleanup file identity changed",
                        ));
                    }
                    budget()?;
                    delete_by_handle(&file)
                });
            if let Err(error) = removed {
                pending.push(PendingCleanup {
                    name: entry.name,
                    id: Some(entry.id),
                    error,
                });
                return true;
            }
            false
        });
        if self.files.is_empty() {
            let removed = budget()
                .and_then(|()| directory.validate(&directory.directory, true))
                .and_then(|id| {
                    if id != directory.id {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "cleanup directory identity changed",
                        ));
                    }
                    budget()?;
                    delete_by_handle(&directory.directory)
                });
            match removed {
                Ok(()) => self.directory = None,
                Err(error) => pending.push(PendingCleanup {
                    name: ".",
                    id: Some(directory.id),
                    error,
                }),
            }
        }
        pending
    }
}

impl Drop for FrozenResources {
    fn drop(&mut self) {
        if self.cleanup_deadline.is_some() {
            // A bounded owner already received the unresolved identities.
            return;
        }
        for pending in self.close() {
            tracing::warn!(resource = pending.name, inode = ?pending.id, kind = ?pending.error.kind(),
                "frozen resource cleanup pending");
        }
    }
}

#[cfg(test)]
#[path = "tests/frozen_resources.rs"]
mod tests;
