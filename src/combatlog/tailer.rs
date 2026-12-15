//! Tails the active `WoWCombatLog-*.txt` in a flavor's `Logs` directory: finds the newest file by mtime,
//! follows it incrementally by byte offset (poll-based; WoW buffers writes and flushes often but lags), and
//! switches when a newer file appears (a new logging session). Starts at EOF so old fights are never
//! re-uploaded, except it scans back a bounded amount for an `ENCOUNTER_START` with no matching `END` so a
//! pull already in progress at startup is still picked up.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Bytes scanned back from EOF on first attach, looking for an unmatched `ENCOUNTER_START`.
const SCAN_BACK_BYTES: u64 = 32 * 1024 * 1024;
/// Bytes read per poll; bounds memory and per-poll latency on a huge backlog (shouldn't happen once
/// steady-state, but a very bursty raid could write a lot between polls).
const MAX_CHUNK_BYTES: usize = 8 * 1024 * 1024;

/// The newest `WoWCombatLog-*.txt` in `logs_dir` by mtime, if any.
pub fn newest_log_file(logs_dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(logs_dir).ok()?;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        if !(name.starts_with("WoWCombatLog-") && name.ends_with(".txt")) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(best_mtime, _)| mtime > *best_mtime) {
            best = Some((mtime, path));
        }
    }
    best.map(|(_, path)| path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartAt {
    /// Fresh attach: resume from EOF unless a scan-back finds an open encounter.
    EndUnlessOpenPull,
    /// Resume from a known byte offset (not currently used across restarts, kept for future persistence).
    Offset(u64),
}

pub struct Tailer {
    logs_dir: PathBuf,
    path: Option<PathBuf>,
    file: Option<File>,
    offset: u64,
    /// Bytes read since the last complete line, not yet terminated by `\n`.
    partial: Vec<u8>,
    /// The newest `COMBAT_LOG_VERSION` and `ZONE_CHANGE` lines from before where a fresh attach starts reading,
    /// handed out ahead of the next poll's lines. Without them a pull that starts after the companion attached
    /// mid-session had no zone, and the site rejected it.
    preamble: Vec<String>,
}

/// One poll's outcome.
#[derive(Debug, Default)]
pub struct PollResult {
    pub lines: Vec<String>,
    /// The tailer switched to a different (newer, or rotated-in) file.
    pub switched_file: Option<PathBuf>,
}

impl Tailer {
    pub fn new(logs_dir: PathBuf) -> Self {
        Self {
            logs_dir,
            path: None,
            file: None,
            offset: 0,
            partial: Vec::new(),
            preamble: Vec::new(),
        }
    }

    pub fn current_path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Check for a newer/rotated file and read whatever new bytes are available. Safe to call on any
    /// schedule (poll-based); never blocks on WoW.
    pub fn poll(&mut self) -> std::io::Result<PollResult> {
        let mut result = PollResult::default();
        let newest = newest_log_file(&self.logs_dir);

        match (&self.path, &newest) {
            (Some(cur), Some(newest)) if cur == newest => {}
            (_, Some(newest)) => {
                let newest = newest.clone();
                self.attach(&newest)?;
                result.switched_file = Some(newest);
            }
            (_, None) => {
                self.path = None;
                self.file = None;
                return Ok(result);
            }
        }

        result.lines.append(&mut self.preamble);
        let Some(file) = &mut self.file else { return Ok(result) };
        let meta = file.metadata()?;
        let size = meta.len();
        if size < self.offset {
            // Truncated or replaced under the same name: restart from the top.
            self.offset = 0;
            self.partial.clear();
            file.seek(SeekFrom::Start(0))?;
        }
        if size == self.offset {
            return Ok(result);
        }

        let to_read = ((size - self.offset) as usize).min(MAX_CHUNK_BYTES);
        file.seek(SeekFrom::Start(self.offset))?;
        let mut buf = vec![0u8; to_read];
        let read = file.read(&mut buf)?;
        buf.truncate(read);
        self.offset += read as u64;

        self.partial.extend_from_slice(&buf);
        let mut lines = Vec::new();
        let mut start = 0usize;
        while let Some(pos) = memchr_newline(&self.partial[start..]) {
            let end = start + pos;
            let mut line_bytes = &self.partial[start..end];
            if line_bytes.last() == Some(&b'\r') {
                line_bytes = &line_bytes[..line_bytes.len() - 1];
            }
            lines.push(String::from_utf8_lossy(line_bytes).into_owned());
            start = end + 1;
        }
        self.partial.drain(..start);
        result.lines.extend(lines);
        Ok(result)
    }

    fn attach(&mut self, path: &Path) -> std::io::Result<()> {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        let (offset, preamble) = if self.path.is_none() {
            scan_back_for_open_pull(&mut file, len).unwrap_or((len, Vec::new()))
        } else {
            (0, Vec::new()) // a brand new file (rotation): nothing to re-upload, start at its beginning
        };
        self.preamble = preamble;
        file.seek(SeekFrom::Start(offset))?;
        self.path = Some(path.to_owned());
        self.file = Some(file);
        self.offset = offset;
        self.partial.clear();
        Ok(())
    }
}

fn memchr_newline(buf: &[u8]) -> Option<usize> {
    buf.iter().position(|&b| b == b'\n')
}

/// A line found by the scan-back: its byte offset in the file, and its bytes.
type FoundLine<'a> = Option<(u64, &'a [u8])>;

/// Scan the last [`SCAN_BACK_BYTES`] of the file for an `ENCOUNTER_START` with no matching
/// `ENCOUNTER_END` after it: if found, resume from that line's start so the in-progress pull is still
/// captured; otherwise resume from EOF. Also returns the newest header and zone lines before that point, in
/// file order (the tailer's preamble).
fn scan_back_for_open_pull(file: &mut File, len: u64) -> std::io::Result<(u64, Vec<String>)> {
    let scan_from = len.saturating_sub(SCAN_BACK_BYTES);
    file.seek(SeekFrom::Start(scan_from))?;
    let mut buf = Vec::with_capacity((len - scan_from) as usize);
    file.take(len - scan_from).read_to_end(&mut buf)?;

    let mut last_start_offset: Option<u64> = None;
    let mut last_end_offset: Option<u64> = None;
    // (offset, line) of the newest header / zone change, and of the newest ones before the last START.
    let mut header: FoundLine = None;
    let mut zone: FoundLine = None;
    let mut before_start: (FoundLine, FoundLine) = (None, None);
    let mut pos: usize = 0;
    // The first line in the window may be a partial line cut mid-way through; skip to the first newline.
    if scan_from > 0
        && let Some(nl) = memchr_newline(&buf)
    {
        pos = nl + 1;
    }
    while pos < buf.len() {
        let line_start = pos;
        let end = memchr_newline(&buf[pos..]).map(|p| pos + p).unwrap_or(buf.len());
        let line = &buf[line_start..end];
        let line_offset = scan_from + line_start as u64;
        if contains(line, b"ENCOUNTER_START") {
            last_start_offset = Some(line_offset);
            before_start = (header, zone);
        } else if contains(line, b"ENCOUNTER_END") {
            last_end_offset = Some(line_offset);
        } else if contains(line, b"COMBAT_LOG_VERSION") {
            header = Some((line_offset, line));
        } else if contains(line, b"ZONE_CHANGE") {
            zone = Some((line_offset, line));
        }
        pos = end + 1;
    }

    let (offset, (header, zone)) = match (last_start_offset, last_end_offset) {
        (Some(start), Some(end)) if start > end => (start, before_start),
        (Some(start), None) => (start, before_start),
        _ => (len, (header, zone)),
    };
    let mut preamble: Vec<(u64, &[u8])> = [header, zone].into_iter().flatten().collect();
    preamble.sort_by_key(|(at, _)| *at);
    let preamble = preamble
        .into_iter()
        .map(|(_, line)| {
            String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line)).into_owned()
        })
        .collect();
    Ok((offset, preamble))
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    #[test]
    fn reads_lines_appended_in_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WoWCombatLog-010124_000000.txt");
        std::fs::write(&path, b"").unwrap();
        let mut tailer = Tailer::new(dir.path().to_owned());
        // first poll on an empty file: nothing to read.
        let r = tailer.poll().unwrap();
        assert!(r.lines.is_empty());

        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            write!(f, "11/16/2026 23:00:00.0000  ZONE_CHANGE,0,\"Nowhere\",0\r\n").unwrap();
            write!(f, "11/16/2026 23:00:01.0000  ZONE_CHANGE,0,\"Else").unwrap(); // partial line, no \n yet
        }
        let r = tailer.poll().unwrap();
        assert_eq!(
            r.lines,
            vec!["11/16/2026 23:00:00.0000  ZONE_CHANGE,0,\"Nowhere\",0".to_owned()]
        );

        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            write!(f, "where\",0\r\n").unwrap();
        }
        let r = tailer.poll().unwrap();
        assert_eq!(
            r.lines,
            vec!["11/16/2026 23:00:01.0000  ZONE_CHANGE,0,\"Elsewhere\",0".to_owned()]
        );
    }

    #[test]
    fn switches_to_newer_file() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("WoWCombatLog-010124_000000.txt");
        std::fs::write(&old, "11/16/2026 23:00:00.0000  ZONE_CHANGE,0,\"Old\",0\r\n").unwrap();
        let mut tailer = Tailer::new(dir.path().to_owned());
        tailer.poll().unwrap(); // attaches to `old`, starts at EOF (no open pull)

        std::thread::sleep(std::time::Duration::from_millis(20));
        let new = dir.path().join("WoWCombatLog-010124_010000.txt");
        std::fs::write(&new, "11/16/2026 23:00:00.0000  ZONE_CHANGE,0,\"New\",0\r\n").unwrap();
        let r = tailer.poll().unwrap();
        assert_eq!(r.switched_file.as_deref(), Some(new.as_path()));
        assert_eq!(r.lines, vec!["11/16/2026 23:00:00.0000  ZONE_CHANGE,0,\"New\",0".to_owned()]);
    }

    #[test]
    fn truncated_file_restarts_from_zero() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WoWCombatLog-010124_000000.txt");
        std::fs::write(&path, "11/16/2026 23:00:00.0000  ZONE_CHANGE,0,\"One\",0\r\n11/16/2026 23:00:01.0000  ZONE_CHANGE,0,\"Two\",0\r\n").unwrap();
        let mut tailer = Tailer::new(dir.path().to_owned());
        // First poll attaches at EOF (no open pull in this content): only the newest zone line, as context.
        let r = tailer.poll().unwrap();
        assert_eq!(r.lines, vec!["11/16/2026 23:00:01.0000  ZONE_CHANGE,0,\"Two\",0".to_owned()]);

        // The file is replaced with shorter content under the same name (truncated/rotated in place).
        std::fs::write(&path, "11/16/2026 23:00:02.0000  ZONE_CHANGE,0,\"Restarted\",0\r\n")
            .unwrap();
        let r = tailer.poll().unwrap();
        assert_eq!(
            r.lines,
            vec!["11/16/2026 23:00:02.0000  ZONE_CHANGE,0,\"Restarted\",0".to_owned()]
        );
    }

    #[test]
    fn startup_skips_to_eof_when_no_open_pull() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WoWCombatLog-010124_000000.txt");
        std::fs::write(
            &path,
            "11/16/2026 23:00:00.0000  ENCOUNTER_START,1,\"Boss\",1,5,33\r\n11/16/2026 23:00:10.0000  ENCOUNTER_END,1,\"Boss\",1,5,1,10000\r\n",
        )
        .unwrap();
        let mut tailer = Tailer::new(dir.path().to_owned());
        let r = tailer.poll().unwrap();
        assert!(r.lines.is_empty(), "closed encounters at startup must not be re-uploaded");
    }

    #[test]
    fn startup_hands_out_the_newest_header_and_zone_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WoWCombatLog-010124_000000.txt");
        let header = "12/14/2026 20:55:55.278-6  COMBAT_LOG_VERSION,22,ADVANCED_LOG_ENABLED,1,BUILD_VERSION,1.60.1,PROJECT_ID,18";
        let zone = "12/14/2026 21:31:12.082-6  ZONE_CHANGE,249,\"Onyxia's Lair\",0";
        std::fs::write(
            &path,
            format!("{header}\r\n12/14/2026 21:28:37.510-6  ZONE_CHANGE,1,\"Dustwallow Marsh\",0\r\n{zone}\r\n"),
        )
        .unwrap();
        let mut tailer = Tailer::new(dir.path().to_owned());
        let r = tailer.poll().unwrap();
        assert_eq!(r.lines, vec![header.to_owned(), zone.to_owned()]);
        assert!(tailer.poll().unwrap().lines.is_empty(), "handed out once");
    }

    #[test]
    fn startup_picks_up_open_encounter_in_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WoWCombatLog-010124_000000.txt");
        std::fs::write(
            &path,
            "11/16/2026 23:00:00.0000  ENCOUNTER_START,1,\"Boss\",1,5,33\r\n11/16/2026 23:00:05.0000  ZONE_CHANGE,0,\"Nowhere\",0\r\n",
        )
        .unwrap();
        let mut tailer = Tailer::new(dir.path().to_owned());
        let r = tailer.poll().unwrap();
        assert_eq!(
            r.lines.len(),
            2,
            "an open encounter at startup must be picked up from its START"
        );
        assert!(r.lines[0].contains("ENCOUNTER_START"));
    }
}
