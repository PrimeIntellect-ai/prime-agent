//! `pull_bot_files`: copy one file or directory out of a bot. The bot has no
//! platform credential and no shared path, so the supervisor streams a tar
//! archive of the path over the exec stream and unpacks it on this machine.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use pa_sandbox::CommandSpec;
use pa_types::daemon::DaemonCommand;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::commands::BOT_DEADLINE;
use super::{BotManager, BotRecord};
use crate::protocol::{response_failure, response_success, DaemonResponse};
use crate::supervisor::Supervisor;

/// The largest archive one pull takes, streamed and decoded alike: the
/// gzip stream is capped as it arrives, and the member sizes the
/// archive declares are capped before any write. A larger one fails; it
/// is never cut.
pub const MAX_PULL_BYTES: u64 = 256 * 1024 * 1024;

/// The most members one pull takes. The compressed stream alone cannot
/// bound a gzip archive of near-empty entries, so the count does.
pub const MAX_PULL_ENTRIES: usize = 100_000;

/// The most bytes one pull decodes. The tar reader consumes GNU long
/// names and PAX extension records without a limit of its own, so the
/// decoded stream itself is capped: twice the pull limit covers the
/// data of an archive at both caps plus its framing and names.
pub const MAX_PULL_DECODED_BYTES: u64 = 2 * MAX_PULL_BYTES;

/// The deepest member path one pull takes. The pre-write pass plans
/// each member's ancestors, so the depth bounds that memory; a deeper
/// name is refused before any walk.
pub const MAX_PULL_DEPTH: usize = 128;

/// A reader that fails once more than `cap` bytes were read: the decoded
/// stream of a gzip archive stays bounded even where the tar reader
/// reads extension data without a limit of its own.
struct Capped<R> {
    reader: R,
    remaining: u64,
}

impl<R: std::io::Read> std::io::Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.reader.read(buf)?;
        if u64::try_from(read).is_ok_and(|read| read > self.remaining) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the bot archive decodes past the pull limit",
            ));
        }
        self.remaining -= read as u64;
        Ok(read)
    }
}

/// The bot's working directory: relative bot paths start here.
const GUEST_HOME: &str = "/root";

/// The guest directory and the entry name to archive for `path`. The
/// path is taken verbatim: a file whose name carries leading or
/// trailing spaces is that file, not its trimmed twin.
fn guest_target(path: &str) -> Result<(String, String)> {
    if path.is_empty() {
        bail!("name one file or directory in the bot, not {path:?}");
    }
    let full = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("{GUEST_HOME}/{path}")
    };
    let full = full.trim_end_matches('/');
    let (dir, name) = full.rsplit_once('/').unwrap_or(("", full));
    if name.is_empty() || name == "." || name == ".." {
        bail!("name one file or directory in the bot, not {path:?}");
    }
    let dir = if dir.is_empty() { "/" } else { dir };
    Ok((dir.to_string(), name.to_string()))
}

/// Copy `reader` to `writer`, failing once more than `cap` bytes arrive.
async fn copy_capped<R, W>(reader: &mut R, writer: &mut W, cap: u64) -> Result<u64>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            writer.flush().await?;
            return Ok(total);
        }
        total += u64::try_from(read)?;
        if total > cap {
            bail!("the bot path is larger than the pull limit of {cap} bytes");
        }
        writer.write_all(&buffer[..read]).await?;
    }
}

/// The target of one archive member under `dest`. Only plain relative
/// names are taken, and no existing symlink on the way is followed.
fn member_target(dest: &Path, name: &Path) -> Result<PathBuf> {
    if name.as_os_str().is_empty()
        || !name
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        bail!(
            "the bot archive has an unsafe member name: {}",
            name.display()
        );
    }
    let mut target = dest.to_path_buf();
    for component in name.components() {
        target.push(component);
        let is_symlink =
            std::fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_symlink());
        if is_symlink {
            bail!(
                "{} is a symlink; a pull never writes through one",
                target.display()
            );
        }
    }
    Ok(target)
}

/// Every path from `dest` down to `target` must be absent or a
/// directory: an existing file a member would land on or write through
/// refuses the whole archive before any write, instead of failing the
/// write pass after earlier members were written.
fn preflight_conflicts(dest: &Path, target: &Path) -> Result<()> {
    let relative = target
        .strip_prefix(dest)
        .context("the member target escapes the pull destination")?;
    let mut path = dest.to_path_buf();
    for component in relative.components() {
        path.push(component);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            // Absent: nothing below it exists either.
            Err(_) => return Ok(()),
            Ok(_) => bail!(
                "{} exists and is not a directory; a pull never writes into it",
                path.display()
            ),
        }
    }
    Ok(())
}

/// Unpack the gzip `archive` under `dest`. Only `expected` — the file or
/// directory [`guest_target`] named — and what sits under it is taken,
/// and only regular files and directories. No existing file is replaced,
/// and no member writes into an existing non-directory. Every member is
/// checked before the first write, so a refused archive writes nothing.
/// Returns the written files.
fn unpack(archive: &Path, dest: &Path, expected: &str) -> Result<Vec<PathBuf>> {
    let open = || -> Result<tar::Archive<Capped<flate2::read::GzDecoder<std::fs::File>>>> {
        Ok(tar::Archive::new(Capped {
            reader: flate2::read::GzDecoder::new(std::fs::File::open(archive)?),
            remaining: MAX_PULL_DECODED_BYTES,
        }))
    };
    // The planned members, by target: whether each is a directory. A
    // member never writes through a file the same archive places above
    // or under it, so the write pass cannot fail midway either.
    let mut seen: std::collections::HashMap<PathBuf, bool> = std::collections::HashMap::new();
    // Every path some planned member sits under.
    let mut parents = std::collections::HashSet::new();
    let mut declared = 0u64;
    for entry in open()?.entries()? {
        let entry = entry?;
        let name = entry.path()?.into_owned();
        let kind = entry.header().entry_type();
        if kind == tar::EntryType::XGlobalHeader {
            continue;
        }
        // Only the named entry and what sits under it is taken: a rooted
        // guest cannot plant files the owner did not ask for.
        if name
            .components()
            .next()
            .and_then(|component| component.as_os_str().to_str())
            != Some(expected)
        {
            bail!(
                "the bot archive holds {}, which is not {expected:?} or under it",
                name.display()
            );
        }
        if seen.len() >= MAX_PULL_ENTRIES {
            bail!("the bot archive holds more than {MAX_PULL_ENTRIES} entries");
        }
        if name.components().count() > MAX_PULL_DEPTH {
            bail!(
                "the bot archive member {} nests deeper than {MAX_PULL_DEPTH}",
                name.display()
            );
        }
        if parents.len() >= MAX_PULL_ENTRIES {
            bail!("the bot archive nests past the pull limit of {MAX_PULL_ENTRIES} paths");
        }
        let target = member_target(dest, &name)?;
        let directory = kind == tar::EntryType::Directory;
        // A name the archive holds twice, whatever its kinds, would fail
        // the write pass after earlier members were written.
        if seen.insert(target.clone(), directory).is_some() {
            bail!("the bot archive holds {} twice", name.display());
        }
        if !directory && parents.contains(&target) {
            bail!(
                "{} is both a file and a directory in the bot archive",
                target.display()
            );
        }
        for ancestor in target.ancestors().skip(1) {
            if ancestor == dest {
                break;
            }
            parents.insert(ancestor.to_path_buf());
            if seen.get(ancestor) == Some(&false) {
                bail!(
                    "{} is both a file and a directory in the bot archive",
                    ancestor.display()
                );
            }
        }
        preflight_conflicts(dest, &target)?;
        match kind {
            tar::EntryType::Directory => {}
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                if std::fs::symlink_metadata(&target).is_ok() {
                    bail!("{} exists; a pull never replaces a file", target.display());
                }
                // The declared sizes bound what the write pass can write,
                // before any of it is written. The entry's own size is
                // the effective one: a PAX record can override the
                // header's field.
                declared = declared.saturating_add(entry.size());
                if declared > MAX_PULL_BYTES {
                    bail!("the bot path is larger than the pull limit of {MAX_PULL_BYTES} bytes");
                }
            }
            other => bail!(
                "the bot archive member {} is a {other:?}; only files and directories are pulled",
                name.display()
            ),
        }
    }
    let mut written = Vec::new();
    for entry in open()?.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind == tar::EntryType::XGlobalHeader {
            continue;
        }
        let target = member_target(dest, &entry.path()?)?;
        if kind == tar::EntryType::Directory {
            std::fs::create_dir_all(&target)?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .with_context(|| format!("cannot write {}", target.display()))?;
        std::io::copy(&mut entry, &mut file)?;
        written.push(target);
    }
    Ok(written)
}

impl BotManager {
    /// Archive `name` under `dir` in the bot with `tar` and write the
    /// gzip archive to `archive`, at most [`MAX_PULL_BYTES`]. Returns
    /// the archive size.
    ///
    /// # Errors
    ///
    /// Returns the error when the bot has no sandbox, the stream fails, the
    /// archive is over the limit, or `tar` fails in the bot.
    pub async fn archive_path(
        &self,
        bot: &BotRecord,
        dir: &str,
        name: &str,
        archive: &Path,
    ) -> Result<u64> {
        let sandbox_id = bot
            .sandbox_id
            .as_deref()
            .with_context(|| format!("the bot {} has no sandbox", bot.name))?;
        let command = CommandSpec {
            cmd: "tar".into(),
            args: vec![
                "-C".into(),
                dir.into(),
                "-czf".into(),
                "-".into(),
                "--".into(),
                name.into(),
            ],
            envs: std::collections::BTreeMap::new(),
            cwd: None,
        };
        let mut halves = self
            .platform
            .open_stream_capped(
                sandbox_id,
                &command,
                usize::try_from(MAX_PULL_BYTES).unwrap_or(usize::MAX),
            )
            .await?;
        let mut file = tokio::fs::File::create(archive).await?;
        // Dropping the halves on an error ends the guest process.
        let size = copy_capped(&mut halves.read, &mut file, MAX_PULL_BYTES).await?;
        let end = halves.ended.await.unwrap_or_default();
        if !end.is_success() {
            bail!("tar in the bot failed: {}", end.explanation());
        }
        Ok(size)
    }
}

impl Supervisor {
    /// `pull_bot_files`: copy one path out of a bot its owner names into
    /// `dest`. A paused bot is resumed, and paused again after the grace.
    pub(crate) async fn handle_pull_bot_files(
        self: &Arc<Self>,
        command_id: &str,
        command: &DaemonCommand,
    ) -> DaemonResponse {
        let DaemonCommand::PullBotFiles {
            bot_id,
            owner_session_id,
            path,
            dest,
            ..
        } = command
        else {
            return response_failure(Some(command_id), "pull_bot_files", "invalid command", None);
        };
        // The pull runs in its own task, so a dropped request never skips
        // its cleanup.
        let this = Arc::clone(self);
        let (bot_id, owner_session_id, path, dest) = (
            bot_id.clone(),
            owner_session_id.clone(),
            path.clone(),
            PathBuf::from(dest),
        );
        let pulled = tokio::spawn(async move {
            this.pull_bot_files(&bot_id, &owner_session_id, &path, &dest)
                .await
        })
        .await
        .unwrap_or_else(|error| Err(anyhow::anyhow!("the pull task failed: {error}")));
        match pulled {
            Ok((files, bytes)) => response_success(
                Some(command_id),
                "pull_bot_files",
                Some(json!({ "files": files, "bytes": bytes })),
            ),
            Err(error) => response_failure(
                Some(command_id),
                "pull_bot_files",
                &format!("{error:#}"),
                None,
            ),
        }
    }

    async fn pull_bot_files(
        self: &Arc<Self>,
        bot_id: &str,
        owner_session_id: &str,
        path: &str,
        dest: &Path,
    ) -> Result<(Vec<PathBuf>, u64)> {
        if !dest.is_absolute() {
            bail!("the pull destination must be an absolute directory");
        }
        let (dir, name) = guest_target(path)?;
        let manager = super::manager_for(&self.options.agent_dir)?;
        let record = manager
            .list()
            .into_iter()
            .find(|bot| bot.bot_id == bot_id && bot.owner_session_id == owner_session_id)
            .ok_or_else(|| anyhow::anyhow!("Unknown bot: {bot_id}"))?;
        // A mirrored child row belongs to its parent bot's daemon, which
        // owns its lifecycle: this daemon never resumes or archives it.
        if !manager.manages(&record) {
            bail!(
                "the bot {} belongs to another bot; its parent bot pauses and resumes it",
                record.name
            );
        }
        tokio::fs::create_dir_all(dest).await?;
        // The archive is staged under the daemon's own bots directory,
        // not `dest`: a daemon killed mid-pull leaves nothing behind in
        // the owner's working directory.
        let stage = self.options.agent_dir.join("bots");
        tokio::fs::create_dir_all(&stage).await?;
        let archive = stage.join(format!("bot-pull-{}.tgz", uuid::Uuid::new_v4().simple()));
        // The idle pause skips an attached bot, so it cannot cut the stream.
        let guard = manager.attach_guard(bot_id);
        let archived = tokio::time::timeout(BOT_DEADLINE, async {
            let record = manager.ensure_running(&record.bot_id).await?;
            manager.archive_path(&record, &dir, &name, &archive).await
        })
        .await
        .unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "the pull did not finish within {BOT_DEADLINE:?}"
            ))
        });
        drop(guard);
        // Pause the bot again once it is idle.
        self.follow_bot(bot_id);
        let unpacked = match archived {
            Ok(bytes) => {
                let (archive, dest) = (archive.clone(), dest.to_path_buf());
                tokio::task::spawn_blocking(move || unpack(&archive, &dest, &name))
                    .await
                    .context("the unpack task failed")
                    .and_then(|unpacked| unpacked)
                    .map(|files| (files, bytes))
            }
            Err(error) => Err(error),
        };
        let _ = tokio::fs::remove_file(&archive).await;
        unpacked
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::exec_stream::ExecEnd;
    use super::super::platform::BotPlatform;
    use super::super::tests::{spec, FakePlatform};
    use super::*;

    #[test]
    fn guest_targets_resolve_against_the_bot_home() {
        assert_eq!(
            guest_target("out/run/").unwrap(),
            ("/root/out".to_string(), "run".to_string())
        );
        assert_eq!(
            guest_target("/tmp/a.txt").unwrap(),
            ("/tmp".to_string(), "a.txt".to_string())
        );
        assert!(guest_target("..").is_err());
        assert!(guest_target("/").is_err());
        assert!(guest_target("").is_err());
        // Names keep their whitespace: the trailing space is the file.
        assert_eq!(
            guest_target("/root/report ").unwrap(),
            ("/root".to_string(), "report ".to_string())
        );
        assert_eq!(
            guest_target(" lead").unwrap(),
            ("/root".to_string(), " lead".to_string())
        );
    }

    #[tokio::test]
    async fn a_stream_over_the_cap_fails() {
        let mut sink = Vec::new();
        let mut data: &[u8] = &[7u8; 100];
        assert!(copy_capped(&mut data, &mut sink, 99).await.is_err());
        let mut data: &[u8] = &[7u8; 100];
        sink.clear();
        assert_eq!(copy_capped(&mut data, &mut sink, 100).await.unwrap(), 100);
        assert_eq!(sink.len(), 100);
    }

    /// A gzip archive of the entries `build` appends, the shape the
    /// bot's `tar -czf` writes.
    fn archive_with(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), gzipped(&archive_bytes(build))).unwrap();
        file
    }

    /// The gzip bytes the guest's `tar -czf` streams.
    fn gzipped(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn archive_bytes(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        build(&mut builder);
        builder.into_inner().unwrap()
    }

    fn header(kind: tar::EntryType, size: u64) -> tar::Header {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(size);
        header.set_mode(0o644);
        header
    }

    #[test]
    fn unpack_takes_files_and_dirs_and_refuses_unsafe_members() {
        let dest = tempfile::tempdir().unwrap();
        let good = archive_with(|builder| {
            builder
                .append_data(&mut header(tar::EntryType::Directory, 0), "run", &[][..])
                .unwrap();
            builder
                .append_data(
                    &mut header(tar::EntryType::Regular, 2),
                    "run/a.txt",
                    &b"hi"[..],
                )
                .unwrap();
        });
        let files = unpack(good.path(), dest.path(), "run").unwrap();
        assert_eq!(files, [dest.path().join("run/a.txt")]);
        assert_eq!(std::fs::read(&files[0]).unwrap(), b"hi");
        // An existing file is never replaced.
        assert!(unpack(good.path(), dest.path(), "run").is_err());

        // A refused member fails the whole archive before any write.
        let link = archive_with(|builder| {
            builder
                .append_data(
                    &mut header(tar::EntryType::Regular, 2),
                    "run/first.txt",
                    &b"hi"[..],
                )
                .unwrap();
            let mut link = header(tar::EntryType::Symlink, 0);
            builder.append_link(&mut link, "run/evil", "/etc").unwrap();
        });
        assert!(unpack(link.path(), dest.path(), "run").is_err());
        assert!(!dest.path().join("run/first.txt").exists());

        // An existing symlink under `dest` is never written through.
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), dest.path().join("out")).unwrap();
            let through = archive_with(|builder| {
                builder
                    .append_data(
                        &mut header(tar::EntryType::Regular, 2),
                        "out/x.txt",
                        &b"hi"[..],
                    )
                    .unwrap();
            });
            assert!(unpack(through.path(), dest.path(), "out").is_err());
            assert!(!outside.path().join("x.txt").exists());
        }

        // `..` and absolute names, written raw: the builder refuses them.
        for name in ["../escape", "/abs"] {
            let mut header = header(tar::EntryType::Regular, 1);
            header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            let mut bytes = header.as_bytes().to_vec();
            bytes.extend_from_slice(&[b'x'; 512]);
            bytes.extend_from_slice(&[0u8; 1024]);
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), gzipped(&bytes)).unwrap();
            assert!(unpack(file.path(), dest.path(), "run").is_err(), "{name}");
        }
        assert!(!dest.path().parent().unwrap().join("escape").exists());
    }

    #[test]
    fn unpack_takes_only_the_named_entry() {
        let dest = tempfile::tempdir().unwrap();
        let planted = archive_with(|builder| {
            builder
                .append_data(
                    &mut header(tar::EntryType::Regular, 2),
                    "run/a.txt",
                    &b"hi"[..],
                )
                .unwrap();
            builder
                .append_data(
                    &mut header(tar::EntryType::Regular, 5),
                    ".envrc",
                    &b"evil!"[..],
                )
                .unwrap();
        });
        // A member outside `run` refuses the whole archive, and nothing
        // is written — not even the member that would have fit.
        assert!(unpack(planted.path(), dest.path(), "run").is_err());
        assert!(!dest.path().join("run/a.txt").exists());
        assert!(!dest.path().join(".envrc").exists());

        // The named entry alone unpacks.
        let clean = archive_with(|builder| {
            builder
                .append_data(
                    &mut header(tar::EntryType::Regular, 2),
                    "run/a.txt",
                    &b"hi"[..],
                )
                .unwrap();
        });
        assert!(unpack(clean.path(), dest.path(), "run").is_ok());
        assert_eq!(std::fs::read(dest.path().join("run/a.txt")).unwrap(), b"hi");
    }

    #[test]
    fn a_duplicate_member_is_refused_before_any_write() {
        let dest = tempfile::tempdir().unwrap();
        let duplicate = archive_with(|builder| {
            builder
                .append_data(
                    &mut header(tar::EntryType::Regular, 2),
                    "run/a.txt",
                    &b"hi"[..],
                )
                .unwrap();
            builder
                .append_data(
                    &mut header(tar::EntryType::Regular, 2),
                    "run/b.txt",
                    &b"yo"[..],
                )
                .unwrap();
            builder
                .append_data(
                    &mut header(tar::EntryType::Regular, 5),
                    "run/a.txt",
                    &b"evil\n"[..],
                )
                .unwrap();
        });
        assert!(unpack(duplicate.path(), dest.path(), "run").is_err());
        assert!(!dest.path().join("run/a.txt").exists());
        assert!(!dest.path().join("run/b.txt").exists());
    }

    #[test]
    fn past_the_entry_cap_the_archive_is_refused() {
        let dest = tempfile::tempdir().unwrap();
        // Every member declares an empty size, so the byte cap cannot
        // fire first: only the entry count bounds this archive.
        let over = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            over.path(),
            gzipped(&archive_bytes(|builder| {
                for index in 0..=MAX_PULL_ENTRIES {
                    builder
                        .append_data(
                            &mut header(tar::EntryType::Regular, 0),
                            format!("run/{index}.txt"),
                            &[][..],
                        )
                        .unwrap();
                }
            })),
        )
        .unwrap();
        assert!(unpack(over.path(), dest.path(), "run").is_err());
        assert!(!dest.path().join("run").exists());

        // One entry under the cap still unpacks.
        let under = archive_with(|builder| {
            builder
                .append_data(
                    &mut header(tar::EntryType::Regular, 2),
                    "run/a.txt",
                    &b"hi"[..],
                )
                .unwrap();
        });
        assert!(unpack(under.path(), dest.path(), "run").is_ok());
    }

    #[test]
    fn past_the_declared_size_cap_the_archive_is_refused_before_any_write() {
        let dest = tempfile::tempdir().unwrap();
        // A raw header declaring more than the pull limit: the entries
        // iterator hands out the header without reading the body.
        let mut header = header(tar::EntryType::Regular, MAX_PULL_BYTES + 1);
        header.as_old_mut().name[..7].copy_from_slice(b"run/big");
        header.set_cksum();
        let mut bytes = header.as_bytes().to_vec();
        bytes.extend_from_slice(&[0u8; 1024]);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), gzipped(&bytes)).unwrap();
        assert!(unpack(file.path(), dest.path(), "run").is_err());
        assert!(!dest.path().join("run").exists());
    }

    #[test]
    fn an_existing_file_where_a_member_writes_is_refused_before_any_write() {
        let dest = tempfile::tempdir().unwrap();
        // A directory member whose target exists as a file.
        std::fs::write(dest.path().join("run"), b"occupied").unwrap();
        let onto_file = archive_with(|builder| {
            builder
                .append_data(&mut header(tar::EntryType::Directory, 0), "run", &[][..])
                .unwrap();
            builder
                .append_data(
                    &mut header(tar::EntryType::Regular, 2),
                    "run/a.txt",
                    &b"hi"[..],
                )
                .unwrap();
        });
        assert!(unpack(onto_file.path(), dest.path(), "run").is_err());
        assert_eq!(std::fs::read(dest.path().join("run")).unwrap(), b"occupied");

        // A file member whose ancestor exists as a file.
        let clean = tempfile::tempdir().unwrap();
        std::fs::write(clean.path().join("run"), b"occupied").unwrap();
        let through_file = archive_with(|builder| {
            builder
                .append_data(
                    &mut header(tar::EntryType::Regular, 2),
                    "run/sub/a.txt",
                    &b"hi"[..],
                )
                .unwrap();
        });
        assert!(unpack(through_file.path(), clean.path(), "run").is_err());
        assert_eq!(
            std::fs::read(clean.path().join("run")).unwrap(),
            b"occupied"
        );
    }

    #[test]
    fn a_decoded_stream_past_the_cap_fails() {
        let mut capped = Capped {
            reader: &[7u8; 100][..],
            remaining: 99,
        };
        let mut sink = Vec::new();
        assert!(std::io::Read::read_to_end(&mut capped, &mut sink).is_err());
        let mut capped = Capped {
            reader: &[7u8; 100][..],
            remaining: 100,
        };
        let mut sink = Vec::new();
        std::io::Read::read_to_end(&mut capped, &mut sink).unwrap();
        assert_eq!(sink.len(), 100);
    }

    /// A PAX record that overrides the next member's size: "<len>
    /// size=<value>\n", the length counting the whole record.
    fn pax_size_record(value: u64) -> Vec<u8> {
        let mut len = 0;
        loop {
            let record = format!("{len} size={value}\n");
            if record.len() == len {
                return record.into_bytes();
            }
            len = record.len();
        }
    }

    /// A raw entry header of `kind` with `name` and `size`, checksummed.
    fn raw_header(kind: u8, name: &str, size: u64) -> Vec<u8> {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::new(kind));
        header.set_size(size);
        header.set_mode(0o644);
        let name = name.as_bytes();
        header.as_old_mut().name[..name.len()].copy_from_slice(name);
        header.set_cksum();
        header.as_bytes().to_vec()
    }

    #[test]
    fn a_pax_size_override_cannot_bypass_the_limit() {
        let dest = tempfile::tempdir().unwrap();
        // The header says an empty file; the PAX record before it says
        // past the pull limit. The entry's effective size is the record's.
        let record = pax_size_record(MAX_PULL_BYTES + 1);
        let mut bytes = raw_header(b'x', "PaxHeader", record.len() as u64);
        bytes.extend_from_slice(&record);
        let padding = 512 - record.len() % 512;
        bytes.extend_from_slice(&vec![0u8; padding]);
        bytes.extend_from_slice(&raw_header(b'0', "run/big", 0));
        bytes.extend_from_slice(&[0u8; 1024]);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), gzipped(&bytes)).unwrap();
        assert!(unpack(file.path(), dest.path(), "run").is_err());
        assert!(!dest.path().join("run").exists());
    }

    #[test]
    fn a_deeper_member_path_than_the_pull_takes_is_refused() {
        let dest = tempfile::tempdir().unwrap();
        let deep = format!("run/{}x", "a/".repeat(MAX_PULL_DEPTH));
        let deep = archive_with(|builder| {
            builder
                .append_data(
                    &mut header(tar::EntryType::Regular, 2),
                    deep.as_str(),
                    &b"hi"[..],
                )
                .unwrap();
        });
        assert!(unpack(deep.path(), dest.path(), "run").is_err());
        assert!(!dest.path().join("run").exists());

        // A path at the cap still unpacks.
        let at_cap = format!("run/{}x", "a/".repeat(MAX_PULL_DEPTH - 2));
        let at_cap = archive_with(|builder| {
            builder
                .append_data(
                    &mut header(tar::EntryType::Regular, 2),
                    at_cap.as_str(),
                    &b"hi"[..],
                )
                .unwrap();
        });
        assert!(unpack(at_cap.path(), dest.path(), "run").is_ok());
    }

    #[test]
    fn a_member_never_writes_through_another_member() {
        let dest = tempfile::tempdir().unwrap();
        // The file first, then a member under it.
        let file_first = archive_with(|builder| {
            builder
                .append_data(&mut header(tar::EntryType::Regular, 2), "run", &b"hi"[..])
                .unwrap();
            builder
                .append_data(
                    &mut header(tar::EntryType::Regular, 2),
                    "run/a.txt",
                    &b"hi"[..],
                )
                .unwrap();
        });
        assert!(unpack(file_first.path(), dest.path(), "run").is_err());
        assert!(!dest.path().join("run").exists());

        // The member first, then a file above it.
        let clean = tempfile::tempdir().unwrap();
        let file_last = archive_with(|builder| {
            builder
                .append_data(
                    &mut header(tar::EntryType::Regular, 2),
                    "run/a.txt",
                    &b"hi"[..],
                )
                .unwrap();
            builder
                .append_data(&mut header(tar::EntryType::Regular, 2), "run", &b"hi"[..])
                .unwrap();
        });
        assert!(unpack(file_last.path(), clean.path(), "run").is_err());
        assert!(!clean.path().join("run").exists());
        assert!(!clean.path().join("run/a.txt").exists());
    }

    #[tokio::test(start_paused = true)]
    async fn a_tar_that_fails_in_the_bot_fails_the_archive() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let manager =
            BotManager::new(dir.path(), Arc::clone(&platform) as Arc<dyn BotPlatform>).unwrap();
        let bot = manager.spawn(&spec("bot-pull")).await.unwrap();
        let archive = dir.path().join("pull.tgz");
        {
            let mut state = platform.state();
            state.tar_bytes = gzipped(&archive_bytes(|builder| {
                builder
                    .append_data(
                        &mut header(tar::EntryType::Regular, 2),
                        "report ",
                        &b"hi"[..],
                    )
                    .unwrap();
            }));
            state.tar_end = Some(ExecEnd {
                exit_code: Some(1),
                stderr_tail: "tar: report: Cannot stat".to_string(),
                ..ExecEnd::default()
            });
        }
        let error = manager
            .archive_path(&bot, "/root", "report ", &archive)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("exit code 1"), "{error:#}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_streamed_archive_lands_in_the_stage_file() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let manager =
            BotManager::new(dir.path(), Arc::clone(&platform) as Arc<dyn BotPlatform>).unwrap();
        let bot = manager.spawn(&spec("bot-pull")).await.unwrap();
        let archive = dir.path().join("pull.tgz");
        {
            let mut state = platform.state();
            state.tar_bytes = gzipped(&archive_bytes(|builder| {
                builder
                    .append_data(
                        &mut header(tar::EntryType::Regular, 2),
                        "report ",
                        &b"hi"[..],
                    )
                    .unwrap();
            }));
        }
        let size = manager
            .archive_path(&bot, "/root", "report ", &archive)
            .await
            .unwrap();
        assert!(size > 0);
        // The staged bytes are the gzip archive the guest sent, and the
        // name with its trailing space survives to the unpack.
        let dest = tempfile::tempdir().unwrap();
        let files = unpack(&archive, dest.path(), "report ").unwrap();
        assert_eq!(std::fs::read(&files[0]).unwrap(), b"hi");
    }

    /// A guest stream larger than the fake's duplex buffer still pulls:
    /// the write runs in its own task, so `open_stream` returns before
    /// the buffer fills.
    #[tokio::test(start_paused = true)]
    async fn a_large_tar_stream_still_pulls() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let manager =
            BotManager::new(dir.path(), Arc::clone(&platform) as Arc<dyn BotPlatform>).unwrap();
        let bot = manager.spawn(&spec("bot-pull")).await.unwrap();
        // Incompressible bytes: the gzip stream stays over the duplex
        // buffer's 64 KiB.
        let mut state = 0x2545_f491_u32;
        let bytes: Vec<u8> = (0..200_000)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            })
            .collect();
        platform.state().tar_bytes = gzipped(&bytes);
        let archive = dir.path().join("pull.tgz");
        let size = manager
            .archive_path(&bot, "/root", "report ", &archive)
            .await
            .unwrap();
        assert!(size > 64 * 1024);
    }
}
