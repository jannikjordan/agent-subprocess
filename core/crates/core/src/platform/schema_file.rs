//! A private file for one native schema argument.
//!
//! The caller holds this owner through process settlement. A forced core exit
//! can leave a private directory behind. Cleanup also leaves residue if a path
//! changes or an unrelated entry prevents removing the empty directory. Any
//! cleanup diagnostic is fixed text, independent of paths and schema bytes.

use super::{Identity, TemporaryDirectory, exclusive_directory, resolve, temp_bases};
use crate::claims::{DirectoryAccess, Namespace, walk_directories};
use crate::failure::Failure;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const FILE_NAME: &str = "schema.json";
const CLEANUP_REFUSED: &str = "The core could not clean up a private schema file.";

/// Binds the path served to the CLI to the file and directory created by this run.
pub(crate) struct SchemaFile {
    security: Namespace,
    directory: TemporaryDirectory,
    base_identity: Identity,
    workspace_identity: Identity,
    path: PathBuf,
    file_identity: Option<Identity>,
}

impl SchemaFile {
    /// Write a validated compact schema to the first eligible temporary base.
    pub(crate) fn new(workspace: &Path, schema: &[u8]) -> Result<Self, Failure> {
        Self::new_in(temp_bases(), workspace, schema)
    }

    fn new_in(
        bases: impl IntoIterator<Item = PathBuf>,
        workspace: &Path,
        schema: &[u8],
    ) -> Result<Self, Failure> {
        Self::write_in(bases, workspace, |file| file.write_all(schema))
            .map_err(|_| schema_file_error())
    }

    fn write_in(
        bases: impl IntoIterator<Item = PathBuf>,
        workspace: &Path,
        write: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<Self> {
        let security = Namespace::new()?;
        let workspace_identity = Identity::of(&resolve(workspace)?)?;
        let (created, base_identity) = bases
            .into_iter()
            .find_map(|candidate| {
                let (base, identity) =
                    verified_base(&security, &candidate, &workspace_identity).ok()?;
                let created = exclusive_directory(&base, "provider-cli-schema", |path| {
                    security.create_directory(path)
                })
                .ok()?;
                Some((created, identity))
            })
            .ok_or(io::ErrorKind::PermissionDenied)?;
        let identity = Identity::of(&created).inspect_err(|_| cleanup_diagnostic())?;
        let path = created.join(FILE_NAME);
        let mut owner = Self {
            security,
            directory: TemporaryDirectory {
                path: created,
                identity,
                // This guard verifies both identities before removing either entry.
                recursive_cleanup: false,
            },
            base_identity,
            workspace_identity,
            path,
            file_identity: None,
        };
        owner.verify_directory()?;
        let mut file = owner.security.create_schema_file(&owner.path)?;
        owner.file_identity = Some(Identity::of_file(&file)?);
        owner.security.verify_schema_file(&file)?;
        write(&mut file)?;
        file.sync_all()?;
        drop(file);
        owner.verify()?;
        Ok(owner)
    }

    /// Recheck the file and its parents just before building the native argument.
    pub(crate) fn path_for_launch(&self) -> Result<&Path, Failure> {
        self.verify().map_err(|_| schema_file_error())?;
        Ok(&self.path)
    }

    fn verify_directory(&self) -> io::Result<()> {
        let directory = self.directory.path();
        let base = directory.parent().ok_or(io::ErrorKind::PermissionDenied)?;
        if verify_base(&self.security, base, &self.workspace_identity)? != self.base_identity {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.security
            .verify_directory(directory, DirectoryAccess::Schema)?;
        if Identity::of(directory)? != self.directory.identity {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    fn verify(&self) -> io::Result<()> {
        self.verify_directory()?;
        if let Some(identity) = &self.file_identity {
            let file = self.security.reopen_schema_file(&self.path)?;
            if &Identity::of_file(&file)? != identity {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            self.security.verify_schema_file(&file)?;
        }
        Ok(())
    }

    fn cleanup(&self) -> io::Result<()> {
        self.verify()?;
        if self.file_identity.is_some() {
            fs::remove_file(&self.path)?;
            self.verify_directory()?;
        }
        fs::remove_dir(self.directory.path())
    }
}

impl Drop for SchemaFile {
    fn drop(&mut self) {
        if self.cleanup().is_err() {
            cleanup_diagnostic();
        }
    }
}

fn verified_base(
    security: &Namespace,
    candidate: &Path,
    workspace: &Identity,
) -> io::Result<(PathBuf, Identity)> {
    // Darwin's standard temp paths can use /var as an alias for /private/var.
    // Only the verified resolved path is used. On Windows first check the
    // original path so normalization cannot hide a substituted drive or junction.
    #[cfg(windows)]
    verify_base(security, candidate, workspace)?;
    let base = resolve(candidate)?;
    let identity = verify_base(security, &base, workspace)?;
    Ok((base, identity))
}

fn verify_base(security: &Namespace, base: &Path, workspace: &Identity) -> io::Result<Identity> {
    let root = Namespace::temporary_root(base)?;
    let mut base_identity = None;
    walk_directories(root.to_path_buf(), base, |path| {
        let access = if path == base {
            DirectoryAccess::TemporaryBase
        } else {
            DirectoryAccess::TemporaryAncestor
        };
        security.verify_directory(path, access)?;
        let identity = Identity::of(path)?;
        // Identity also catches case differences or other names for the workspace.
        if &identity == workspace {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if path == base {
            base_identity = Some(identity);
        }
        Ok(())
    })?;
    base_identity.ok_or_else(|| io::ErrorKind::PermissionDenied.into())
}

fn schema_file_error() -> Failure {
    Failure::new(
        "provider_error",
        "The core could not prepare a private schema file.",
    )
}

fn cleanup_diagnostic() {
    let _ = writeln!(io::stderr(), "{CLEANUP_REFUSED}");
}

#[cfg(test)]
mod tests;
