use crate::db::Database;
use crate::util;
use anyhow::{Context, Result};
use rusqlite::{params, Transaction};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use walkdir::{DirEntry, WalkDir};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

#[derive(Debug, Clone, Copy)]
pub struct ScanOptions {
    pub one_file_system: bool,
    pub include_pseudo: bool,
    pub jobs: Option<usize>,
}

#[derive(Debug)]
pub struct ScanResult {
    pub scan_id: i64,
    pub entries: u64,
    pub errors: u64,
    pub total_allocated_size: u64,
}

#[derive(Debug, Default, Clone)]
struct DirAgg {
    total_size: u64,
    allocated_size: u64,
    file_count: u64,
    dir_count: u64,
    symlink_count: u64,
    max_mtime: Option<i64>,
}

#[derive(Debug)]
struct EntryRecord {
    path: PathBuf,
    parent_path: Option<PathBuf>,
    name: String,
    entry_type: EntryType,
    size_bytes: u64,
    allocated_size_bytes: u64,
    mtime: Option<i64>,
    atime: Option<i64>,
    ctime: Option<i64>,
    uid: Option<u32>,
    gid: Option<u32>,
    mode: Option<u32>,
    dev: Option<u64>,
    inode: Option<u64>,
    extension: Option<String>,
    symlink_target: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy)]
enum EntryType {
    File,
    Directory,
    Symlink,
    Other,
}

impl EntryType {
    fn as_str(self) -> &'static str {
        match self {
            EntryType::File => "file",
            EntryType::Directory => "dir",
            EntryType::Symlink => "symlink",
            EntryType::Other => "other",
        }
    }
}

#[derive(Debug)]
enum ScanMessage {
    Entry(EntryRecord),
    Error {
        path: Option<PathBuf>,
        error: String,
    },
}

fn progress_due(elapsed: Duration) -> bool {
    elapsed >= Duration::from_secs(2)
}

fn report_progress(output: &mut Option<impl Write>, entries: u64, errors: u64) {
    let Some(writer) = output.as_mut() else {
        return;
    };
    // A closed diagnostic stream must never interrupt the scan transaction.
    if writeln!(
        writer,
        "Scanning: {entries} entries indexed, {errors} errors"
    )
    .is_err()
    {
        *output = None;
    }
}

pub fn scan_path(database: &mut Database, root: &Path, options: ScanOptions) -> Result<ScanResult> {
    path_text(root).context("scan root cannot be represented losslessly in the SQLite index")?;

    let mut progress = Some(io::stderr());
    let mut last_progress = Instant::now();
    let started_at = util::unix_now();
    let root_dev = fs::symlink_metadata(root)
        .ok()
        .and_then(|m| metadata_dev(&m));

    let tx = database.transaction()?;
    let scan_id = begin_scan(&tx, root, options, started_at)?;

    let mut aggregations: HashMap<PathBuf, DirAgg> = HashMap::new();
    aggregations.entry(root.to_path_buf()).or_default();

    let mut entries = 0_u64;
    let mut errors = 0_u64;

    match record_from_path(root) {
        Ok(record) => {
            aggregate_record(root, &record, &mut aggregations);
            insert_entry(&tx, scan_id, &record)?;
            entries += 1;
        }
        Err(err) => {
            insert_scan_error(&tx, scan_id, Some(root), &format!("{err:#}"))?;
            errors += 1;
        }
    }

    let children = immediate_children(root, options)?;
    let jobs = resolve_jobs(options.jobs, children.len());

    if children.is_empty() {
        insert_directory_totals(&tx, scan_id, &aggregations)?;
        finish_scan(&tx, scan_id, util::unix_now())?;
        tx.commit()?;

        return Ok(ScanResult {
            scan_id,
            entries,
            errors,
            total_allocated_size: aggregations
                .get(root)
                .map(|agg| agg.allocated_size)
                .unwrap_or_default(),
        });
    }

    let (sender, receiver) = mpsc::channel::<ScanMessage>();
    let chunks = chunk_paths(children, jobs);

    thread::scope(|scope| {
        for chunk in chunks {
            let sender = sender.clone();
            let root = root.to_path_buf();

            scope.spawn(move || {
                scan_worker(chunk, &root, options, root_dev, sender);
            });
        }

        drop(sender);

        loop {
            if progress.is_some() && progress_due(last_progress.elapsed()) {
                report_progress(&mut progress, entries, errors);
                last_progress = Instant::now();
            }
            let message = match receiver.recv_timeout(Duration::from_secs(1)) {
                Ok(message) => message,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            match message {
                ScanMessage::Entry(record) => {
                    aggregate_record(root, &record, &mut aggregations);
                    if let Err(err) = insert_entry(&tx, scan_id, &record) {
                        let _ = insert_scan_error(
                            &tx,
                            scan_id,
                            Some(&record.path),
                            &format!("failed to insert entry: {err:#}"),
                        );
                        errors += 1;
                    } else {
                        entries += 1;
                    }
                }
                ScanMessage::Error { path, error } => {
                    let _ = insert_scan_error(&tx, scan_id, path.as_deref(), &error);
                    errors += 1;
                }
            }
        }
    });

    let total_allocated_size = aggregations
        .get(root)
        .map(|agg| agg.allocated_size)
        .unwrap_or_default();

    insert_directory_totals(&tx, scan_id, &aggregations)?;
    finish_scan(&tx, scan_id, util::unix_now())?;
    tx.commit()?;

    Ok(ScanResult {
        scan_id,
        entries,
        errors,
        total_allocated_size,
    })
}

fn scan_worker(
    roots: Vec<PathBuf>,
    scan_root: &Path,
    options: ScanOptions,
    root_dev: Option<u64>,
    sender: mpsc::Sender<ScanMessage>,
) {
    for subtree_root in roots {
        let walker = WalkDir::new(&subtree_root)
            .follow_links(false)
            .same_file_system(options.one_file_system)
            .into_iter()
            .filter_entry(|entry| should_descend(entry, scan_root, options, root_dev));

        for item in walker {
            match item {
                Ok(entry) => match record_from_path(entry.path()) {
                    Ok(record) => {
                        if sender.send(ScanMessage::Entry(record)).is_err() {
                            return;
                        }
                    }
                    Err(err) => {
                        if sender
                            .send(ScanMessage::Error {
                                path: Some(entry.path().to_path_buf()),
                                error: format!("{err:#}"),
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                },
                Err(err) => {
                    if sender
                        .send(ScanMessage::Error {
                            path: err.path().map(Path::to_path_buf),
                            error: err.to_string(),
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
    }
}

fn immediate_children(root: &Path, options: ScanOptions) -> Result<Vec<PathBuf>> {
    let mut children = Vec::new();

    if !root.is_dir() {
        return Ok(children);
    }

    for item in fs::read_dir(root).with_context(|| format!("reading {}", root.display()))? {
        match item {
            Ok(entry) => {
                let path = entry.path();
                if !options.include_pseudo && is_linux_pseudo_path(&path) {
                    continue;
                }
                children.push(path);
            }
            Err(err) => {
                // Root-level read_dir errors are rare and will also be visible through walk errors
                // in typical cases. Keep this function fallible only for opening the root.
                eprintln!("warning: failed to read child of {}: {err}", root.display());
            }
        }
    }

    Ok(children)
}

fn resolve_jobs(requested: Option<usize>, work_items: usize) -> usize {
    let default = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);

    requested.unwrap_or(default).max(1).min(work_items.max(1))
}

fn chunk_paths(paths: Vec<PathBuf>, jobs: usize) -> Vec<Vec<PathBuf>> {
    let mut chunks = vec![Vec::new(); jobs.max(1)];

    for (idx, path) in paths.into_iter().enumerate() {
        chunks[idx % jobs].push(path);
    }

    chunks
        .into_iter()
        .filter(|chunk| !chunk.is_empty())
        .collect()
}

fn begin_scan(
    tx: &Transaction<'_>,
    root: &Path,
    options: ScanOptions,
    started_at: i64,
) -> Result<i64> {
    let root_path = path_text(root)?;
    tx.execute(
        r#"
        INSERT INTO scans(root_path, started_at, status, one_file_system, include_pseudo)
        VALUES (?1, ?2, 'running', ?3, ?4)
        "#,
        params![
            root_path,
            started_at,
            options.one_file_system as i64,
            options.include_pseudo as i64,
        ],
    )?;

    Ok(tx.last_insert_rowid())
}

fn finish_scan(tx: &Transaction<'_>, scan_id: i64, finished_at: i64) -> Result<()> {
    tx.execute(
        "UPDATE scans SET finished_at = ?1, status = 'completed' WHERE id = ?2",
        params![finished_at, scan_id],
    )?;
    Ok(())
}

fn should_descend(
    entry: &DirEntry,
    root: &Path,
    options: ScanOptions,
    root_dev: Option<u64>,
) -> bool {
    if entry.path() == root {
        return true;
    }

    if !options.include_pseudo && is_linux_pseudo_path(entry.path()) {
        return false;
    }

    if options.one_file_system {
        if let (Some(root_dev), Ok(meta)) = (root_dev, entry.metadata()) {
            if metadata_dev(&meta) != Some(root_dev) {
                return false;
            }
        }
    }

    true
}

fn is_linux_pseudo_path(path: &Path) -> bool {
    let pseudo = ["/proc", "/sys", "/dev", "/run"];
    pseudo.iter().any(|prefix| path.starts_with(prefix))
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str().with_context(|| {
        format!(
            "non-UTF-8 filesystem path is unsupported: {:?}",
            path.as_os_str()
        )
    })
}

fn record_from_path(path: &Path) -> Result<EntryRecord> {
    path_text(path)?;

    let path = path.to_path_buf();
    let metadata = fs::symlink_metadata(&path)
        .with_context(|| format!("reading metadata for {}", path.display()))?;

    let file_type = metadata.file_type();
    let entry_type = if file_type.is_symlink() {
        EntryType::Symlink
    } else if file_type.is_dir() {
        EntryType::Directory
    } else if file_type.is_file() {
        EntryType::File
    } else {
        EntryType::Other
    };

    let symlink_target = if matches!(entry_type, EntryType::Symlink) {
        fs::read_link(&path).ok()
    } else {
        None
    };

    if let Some(target) = symlink_target.as_deref() {
        path_text(target).with_context(|| {
            format!(
                "symlink target for {:?} cannot be represented losslessly",
                path.as_os_str()
            )
        })?;
    }

    let name = match path.file_name() {
        Some(name) => name
            .to_str()
            .with_context(|| format!("non-UTF-8 filesystem name is unsupported: {:?}", name))?
            .to_string(),
        None => path_text(&path)?.to_string(),
    };

    let extension = path
        .extension()
        .map(|extension| {
            extension
                .to_str()
                .with_context(|| {
                    format!(
                        "non-UTF-8 filesystem extension is unsupported: {:?}",
                        extension
                    )
                })
                .map(str::to_string)
        })
        .transpose()?;

    Ok(EntryRecord {
        parent_path: path.parent().map(Path::to_path_buf),
        name,
        extension,
        path,
        entry_type,
        size_bytes: metadata.len(),
        allocated_size_bytes: allocated_size(&metadata),
        mtime: metadata_mtime(&metadata),
        atime: metadata_atime(&metadata),
        ctime: metadata_ctime(&metadata),
        uid: metadata_uid(&metadata),
        gid: metadata_gid(&metadata),
        mode: metadata_mode(&metadata),
        dev: metadata_dev(&metadata),
        inode: metadata_inode(&metadata),
        symlink_target,
    })
}

fn aggregate_record(
    root: &Path,
    record: &EntryRecord,
    aggregations: &mut HashMap<PathBuf, DirAgg>,
) {
    let mut current = Some(record.path.as_path());

    while let Some(path) = current {
        if path.starts_with(root) {
            let agg = aggregations.entry(path.to_path_buf()).or_default();
            agg.total_size = agg.total_size.saturating_add(record.size_bytes);
            agg.allocated_size = agg
                .allocated_size
                .saturating_add(record.allocated_size_bytes);

            match record.entry_type {
                EntryType::File => agg.file_count += 1,
                EntryType::Directory => {
                    if record.path != path {
                        agg.dir_count += 1;
                    }
                }
                EntryType::Symlink => agg.symlink_count += 1,
                EntryType::Other => {}
            }

            agg.max_mtime = match (agg.max_mtime, record.mtime) {
                (Some(existing), Some(newer)) => Some(existing.max(newer)),
                (None, Some(newer)) => Some(newer),
                (existing, None) => existing,
            };
        }

        if path == root {
            break;
        }

        current = path.parent();
    }
}

fn insert_entry(tx: &Transaction<'_>, scan_id: i64, record: &EntryRecord) -> Result<()> {
    let path = path_text(&record.path)?;
    let parent_path = record.parent_path.as_deref().map(path_text).transpose()?;
    let symlink_target = record
        .symlink_target
        .as_deref()
        .map(path_text)
        .transpose()?;

    tx.execute(
        r#"
        INSERT INTO entries(
          scan_id, path, parent_path, name, entry_type,
          size_bytes, allocated_size_bytes,
          mtime, atime, ctime,
          uid, gid, mode, dev, inode,
          extension, symlink_target
        )
        VALUES (
          ?1, ?2, ?3, ?4, ?5,
          ?6, ?7,
          ?8, ?9, ?10,
          ?11, ?12, ?13, ?14, ?15,
          ?16, ?17
        )
        "#,
        params![
            scan_id,
            path,
            parent_path,
            record.name,
            record.entry_type.as_str(),
            record.size_bytes as i64,
            record.allocated_size_bytes as i64,
            record.mtime,
            record.atime,
            record.ctime,
            record.uid.map(i64::from),
            record.gid.map(i64::from),
            record.mode.map(i64::from),
            record.dev.map(|v| v as i64),
            record.inode.map(|v| v as i64),
            record.extension,
            symlink_target,
        ],
    )?;

    Ok(())
}

fn insert_directory_totals(
    tx: &Transaction<'_>,
    scan_id: i64,
    aggregations: &HashMap<PathBuf, DirAgg>,
) -> Result<()> {
    let mut stmt = tx.prepare(
        r#"
        INSERT INTO directory_totals(
          scan_id, path, total_size_bytes, allocated_size_bytes,
          file_count, dir_count, symlink_count, max_mtime
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
        "#,
    )?;

    for (path, agg) in aggregations {
        let path = path_text(path)?;
        stmt.execute(params![
            scan_id,
            path,
            agg.total_size as i64,
            agg.allocated_size as i64,
            agg.file_count as i64,
            agg.dir_count as i64,
            agg.symlink_count as i64,
            agg.max_mtime,
        ])?;
    }

    Ok(())
}

fn insert_scan_error(
    tx: &Transaction<'_>,
    scan_id: i64,
    path: Option<&Path>,
    error: &str,
) -> Result<()> {
    // The error text contains a debug representation of invalid byte paths. The path column is
    // deliberately NULL when the path itself is not valid UTF-8 rather than storing lossy text.
    let path = path.and_then(Path::to_str);
    tx.execute(
        "INSERT INTO scan_errors(scan_id, path, error) VALUES (?1, ?2, ?3)",
        params![scan_id, path, error],
    )?;

    Ok(())
}

#[cfg(unix)]
fn allocated_size(metadata: &fs::Metadata) -> u64 {
    metadata.blocks().saturating_mul(512)
}

#[cfg(not(unix))]
fn allocated_size(metadata: &fs::Metadata) -> u64 {
    metadata.len()
}

#[cfg(unix)]
fn metadata_mtime(metadata: &fs::Metadata) -> Option<i64> {
    Some(metadata.mtime())
}
#[cfg(not(unix))]
fn metadata_mtime(metadata: &fs::Metadata) -> Option<i64> {
    metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

#[cfg(unix)]
fn metadata_atime(metadata: &fs::Metadata) -> Option<i64> {
    Some(metadata.atime())
}
#[cfg(not(unix))]
fn metadata_atime(_metadata: &fs::Metadata) -> Option<i64> {
    None
}

#[cfg(unix)]
fn metadata_ctime(metadata: &fs::Metadata) -> Option<i64> {
    Some(metadata.ctime())
}
#[cfg(not(unix))]
fn metadata_ctime(_metadata: &fs::Metadata) -> Option<i64> {
    None
}

#[cfg(unix)]
fn metadata_uid(metadata: &fs::Metadata) -> Option<u32> {
    Some(metadata.uid())
}
#[cfg(not(unix))]
fn metadata_uid(_metadata: &fs::Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
fn metadata_gid(metadata: &fs::Metadata) -> Option<u32> {
    Some(metadata.gid())
}
#[cfg(not(unix))]
fn metadata_gid(_metadata: &fs::Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
fn metadata_mode(metadata: &fs::Metadata) -> Option<u32> {
    Some(metadata.mode())
}
#[cfg(not(unix))]
fn metadata_mode(_metadata: &fs::Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
fn metadata_dev(metadata: &fs::Metadata) -> Option<u64> {
    Some(metadata.dev())
}
#[cfg(not(unix))]
fn metadata_dev(_metadata: &fs::Metadata) -> Option<u64> {
    None
}

#[cfg(unix)]
fn metadata_inode(metadata: &fs::Metadata) -> Option<u64> {
    Some(metadata.ino())
}
#[cfg(not(unix))]
fn metadata_inode(_metadata: &fs::Metadata) -> Option<u64> {
    None
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{metadata_dev, should_descend, ScanOptions};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};
    use walkdir::WalkDir;

    #[test]
    fn short_scans_stay_quiet_until_the_progress_interval() {
        use std::time::Duration;

        assert!(!super::progress_due(Duration::from_millis(1999)));
        assert!(super::progress_due(Duration::from_secs(2)));
    }

    #[test]
    fn broken_progress_stream_is_disabled_after_one_attempt() {
        use std::io::{self, Write};

        struct BrokenPipe(usize);

        impl Write for BrokenPipe {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                self.0 += 1;
                Err(io::ErrorKind::BrokenPipe.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut pipe = BrokenPipe(0);
        let mut output = Some(&mut pipe);
        super::report_progress(&mut output, 10, 0);
        assert!(output.is_none());
        super::report_progress(&mut output, 20, 0);
        assert_eq!(pipe.0, 1);
    }

    #[test]
    fn one_file_system_rejects_entry_from_a_different_device() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock before Unix epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "tidyfs-one-filesystem-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create scan-root fixture");
        let root_dev = metadata_dev(&fs::metadata(&root).expect("scan-root metadata"))
            .expect("Linux metadata has device id");

        let foreign = ["/dev/shm", "/proc", "/sys"].into_iter().find(|path| {
            fs::metadata(path)
                .ok()
                .and_then(|metadata| metadata_dev(&metadata))
                .is_some_and(|dev| dev != root_dev)
        });
        let Some(foreign) = foreign else {
            eprintln!("skipping one-filesystem test: no different-device fixture available");
            let _ = fs::remove_dir_all(root);
            return;
        };

        let entry = WalkDir::new(foreign)
            .max_depth(0)
            .into_iter()
            .next()
            .expect("foreign fixture entry")
            .expect("walk foreign fixture");
        let bounded = ScanOptions {
            one_file_system: true,
            include_pseudo: true,
            jobs: Some(1),
        };
        let unbounded = ScanOptions {
            one_file_system: false,
            ..bounded
        };

        assert!(!should_descend(&entry, &root, bounded, Some(root_dev)));
        assert!(should_descend(&entry, &root, unbounded, Some(root_dev)));

        let _ = fs::remove_dir_all(root);
    }
}
