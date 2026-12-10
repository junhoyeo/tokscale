use super::{
    finish_turns, transcript_turn, TranscriptTurn, MAX_TURNS_PER_SESSION, SAMPLE_WINDOW_BYTES,
};
use serde_json::Value;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const SAMPLE_WINDOWS: u64 = 8;

/// Read a bounded amount from the head, middle and tail of the requested
/// range. A cold oversized snapshot estimates the split across its observed
/// complete replies. Replies between windows or larger than a window may be
/// missed. Sampled calls get equal read weights because context cannot be
/// reconstructed across gaps. Output weights still follow reply size.
pub(super) fn sample_transcript_turns(
    jsonl: &Path,
    start: u64,
    end: u64,
) -> Option<(Vec<TranscriptTurn>, u64)> {
    let length = end.saturating_sub(start);
    if length == 0 {
        return Some((Vec::new(), start));
    }
    let mut file = File::open(jsonl).ok()?;
    let (windows, window_len) = if length <= SAMPLE_WINDOW_BYTES * SAMPLE_WINDOWS {
        (1, length)
    } else {
        (SAMPLE_WINDOWS, SAMPLE_WINDOW_BYTES)
    };
    let mut bytes = vec![0; window_len as usize + 1];
    let mut turns = Vec::new();
    let mut complete_offset = start;

    for window in 0..windows {
        let span = (length - window_len) as u128;
        let offset = start + (span * window as u128 / (windows - 1).max(1) as u128) as u64;
        let preceding = usize::from(offset > 0);
        let sample = &mut bytes[..window_len as usize + preceding];
        file.seek(SeekFrom::Start(offset - preceding as u64)).ok()?;
        file.read_exact(sample).ok()?;
        // Start and end at actual line boundaries. A live writer may finish
        // the last record after this scan, so never commit a partial line.
        let data = &sample[preceding..];
        let Some(last_newline) = data.iter().rposition(|&byte| byte == b'\n') else {
            continue;
        };
        complete_offset = offset + last_newline as u64 + 1;
        let mut lines = data[..last_newline].split(|&byte| byte == b'\n');
        if preceding == 1 && sample[0] != b'\n' {
            lines.next();
        }
        for line in lines {
            let line = String::from_utf8_lossy(line);
            let line = line.trim_start_matches('\u{feff}').trim();
            if !line.starts_with('{') {
                continue;
            }
            if let Ok(record) = serde_json::from_str::<Value>(line) {
                if record
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.starts_with("repl-tool-call:"))
                {
                    continue;
                }
                turns.extend(transcript_turn(&record, 1, line.len() as u128));
            }
        }
    }
    Some((finish_turns(turns, MAX_TURNS_PER_SESSION), complete_offset))
}

/// Most transcripts end at a newline. A valid final record without its newline
/// was already parsed by the small-file parser. A partial record must remain
/// available for a later scan. A footer bigger than a window may be skipped
/// by the sampler even after it becomes complete.
pub(super) fn last_record_boundary(jsonl: &Path, size: u64) -> Option<u64> {
    if size == 0 {
        return Some(0);
    }
    let mut file = File::open(jsonl).ok()?;
    file.seek(SeekFrom::Start(size - 1)).ok()?;
    let mut last = [0];
    file.read_exact(&mut last).ok()?;
    if last[0] == b'\n' {
        return Some(size);
    }
    let start = size.saturating_sub(SAMPLE_WINDOW_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = vec![0; (size - start) as usize];
    file.read_exact(&mut bytes).ok()?;
    let newline = bytes.iter().rposition(|&byte| byte == b'\n');
    let end_of_previous = newline.map_or(0, |index| index + 1);
    if (newline.is_some() || start == 0)
        && serde_json::from_slice::<Value>(&bytes[end_of_previous..]).is_ok()
    {
        return Some(size);
    }
    Some(start + end_of_previous as u64)
}
