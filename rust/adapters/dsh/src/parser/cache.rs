//! Opt-in, local memoization of clean DSH parses only. Never persist raw messages,
//! request headers, session IDs, working directories, calculated costs or diagnostics.
use super::{DshUsageEntry, Header, SessionFold, parse_session_file};
use crate::{Diagnostics, TimestampMs, TokenUsageRaw, cli::environment::Environment};
use ccusage_adapter_common::{
    UnitError,
    jsonl::{self, ReadPolicy},
};
use ring::digest::{self, SHA256};
use rustix::fs::{Mode, OFlags, open, openat, renameat, unlinkat};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    ops::ControlFlow,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

const MIN_BYTES: u64 = 1024 * 1024;
const MAX_CACHE: u64 = 32 * 1024 * 1024;
const READ: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK);

#[derive(Serialize, Deserialize)]
struct Row {
    millis: i64,
    seq: Option<i64>,
    provider: Option<String>,
    model: String,
    input: u64,
    output: u64,
    read: u64,
    write: u64,
    extra: u64,
}

pub(super) struct Snapshot {
    dir: File,
    name: String,
    source: Metadata,
}

fn private(m: &Metadata) -> bool {
    m.uid() == rustix::process::geteuid().as_raw() && m.mode() & 0o077 == 0
}

fn same(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.len() == b.len()
        && (a.mtime(), a.mtime_nsec(), a.ctime(), a.ctime_nsec())
            == (b.mtime(), b.mtime_nsec(), b.ctime(), b.ctime_nsec())
}

fn checksum(path: &Path, data: &[u8]) -> io::Result<digest::Digest> {
    let mut ctx = digest::Context::new(&SHA256);
    // Bump for changes outside this parser that affect the unpriced event representation.
    ctx.update(b"dsh-v1");
    ctx.update(include_bytes!("../parser.rs"));
    ctx.update(&(data.len() as u64).to_le_bytes());
    ctx.update(data);
    let mut file = File::open(path)?;
    let mut buf = vec![0; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(ctx.finish());
        }
        ctx.update(&buf[..n]);
    }
}

impl Snapshot {
    pub(super) fn open(path: &Path) -> Option<Self> {
        let folder = Environment::current().var_os("CCUSAGE_DSH_CACHE_DIR")?;
        let root = Path::new(&folder);
        let source = fs::metadata(path).ok()?;
        if !root.is_absolute()
            || !source.is_file()
            || source.len() < MIN_BYTES
            || !super::is_compressed(path)
        {
            return None;
        }
        // Parallel readers can discover a new cache at the same time. Always
        // validate the directory descriptor, regardless of who created it.
        if !root.exists()
            && let Err(error) = fs::DirBuilder::new().mode(0o700).create(root)
            && error.kind() != io::ErrorKind::AlreadyExists
        {
            return None;
        }
        let dir = File::from(open(root, READ | OFlags::DIRECTORY, Mode::empty()).ok()?);
        if !private(&dir.metadata().ok()?) {
            return None;
        }
        let key = digest::digest(&SHA256, path.as_os_str().as_encoded_bytes());
        let name = key.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        Some(Self { dir, name, source })
    }

    fn unchanged(&self, path: &Path) -> bool {
        fs::metadata(path).is_ok_and(|m| same(&self.source, &m))
    }

    fn restore(&self, path: &Path, diagnostics: &Diagnostics) -> Option<Vec<DshUsageEntry>> {
        let file = File::from(openat(&self.dir, &self.name, READ, Mode::empty()).ok()?);
        let meta = file.metadata().ok()?;
        if !meta.is_file() || !private(&meta) || meta.nlink() != 1 || meta.len() > MAX_CACHE {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_CACHE + 1).read_to_end(&mut bytes).ok()?;
        let (expected, data) = bytes.split_at_checked(32)?;
        if bytes.len() as u64 != meta.len() || checksum(path, data).ok()?.as_ref() != expected {
            return None;
        }
        let rows: Vec<Row> = serde_json::from_slice(data).ok()?;
        // Derive identity from the current header, including the path-based ID fallback.
        let mut session = SessionFold::default();
        let local = diagnostics.isolated();
        jsonl::read(
            path,
            Some(&local),
            ReadPolicy {
                source: jsonl::ReadSource::Zstd,
                ..ReadPolicy::PLAIN
            },
            |line, _, _| {
                if line.bytes().iter().all(u8::is_ascii_whitespace) {
                    return ControlFlow::Continue(());
                }
                session.read_header(line, path, &local);
                ControlFlow::Break(())
            },
        )
        .ok()?;
        let Header::Accepted {
            session_id, cwd, ..
        } = session.header
        else {
            return None;
        };
        if !local.is_empty() || !self.unchanged(path) {
            return None;
        }
        Some(
            rows.into_iter()
                .map(|r| DshUsageEntry {
                    timestamp: TimestampMs::from_millis(r.millis),
                    session_id: session_id.clone(),
                    cwd: cwd.clone(),
                    seq: r.seq,
                    provider: r.provider,
                    model: r.model,
                    usage: TokenUsageRaw {
                        input_tokens: r.input,
                        output_tokens: r.output,
                        cache_read_input_tokens: r.read,
                        cache_creation_input_tokens: r.write,
                        ..Default::default()
                    },
                    report_remainder: r.extra,
                })
                .collect(),
        )
    }

    fn save(&self, path: &Path, entries: &[DshUsageEntry]) -> io::Result<()> {
        let rows: Vec<_> = entries
            .iter()
            .map(|e| Row {
                millis: e.timestamp.as_millis(),
                seq: e.seq,
                provider: e.provider.clone(),
                model: e.model.clone(),
                input: e.usage.input_tokens,
                output: e.usage.output_tokens,
                read: e.usage.cache_read_input_tokens,
                write: e.usage.cache_creation_input_tokens,
                extra: e.report_remainder,
            })
            .collect();
        let data = serde_json::to_vec(&rows)?;
        if data.len() as u64 + 32 > MAX_CACHE {
            return Ok(());
        }
        let hash = checksum(path, &data)?;
        if !self.unchanged(path) {
            return Ok(());
        }
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let temp = format!(
            ".{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let mut file = File::from(openat(
            &self.dir,
            &temp,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )?);
        let written = file
            .write_all(hash.as_ref())
            .and_then(|()| file.write_all(&data))
            .and_then(|()| Ok(renameat(&self.dir, &temp, &self.dir, &self.name)?));
        if written.is_err() {
            let _ = unlinkat(&self.dir, &temp, rustix::fs::AtFlags::empty());
        }
        written
    }

    pub(super) fn read(
        self,
        path: &Path,
        diagnostics: &Diagnostics,
    ) -> Result<Vec<DshUsageEntry>, UnitError> {
        if let Some(entries) = self.restore(path, diagnostics) {
            return Ok(entries);
        }
        let local = diagnostics.isolated();
        let result = parse_session_file(path, &local);
        if local.is_empty()
            && let Ok(entries) = &result
            && !entries.is_empty()
            && self.unchanged(path)
        {
            let _ = self.save(path, entries);
        }
        diagnostics.merge(&local);
        result
    }
}

#[cfg(test)]
mod tests;
