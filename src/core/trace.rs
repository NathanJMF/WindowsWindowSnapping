//! Lightweight structured `TRACE` / `FRAME` JSONL logger with cached enable flag
//! and microsecond timing helpers.
//!
//! Line format matches `tools/analyze-logs.py`:
//! `<seconds> wws: TRACE {"phase":...}`
//! `<seconds> wws: FRAME {"elapsed":...}`

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use serde_json::{Map, Value};

enum TraceSink {
    Stderr,
    File(BufWriter<File>),
}

/// High-resolution microsecond stopwatch for measuring hot-path handler cost.
#[derive(Debug, Clone, Copy)]
pub struct Timer {
    start: Instant,
}

impl Timer {
    #[inline]
    pub fn start() -> Self {
        Self {
            start: Instant::now(),
        }
    }

    #[inline]
    pub fn elapsed_us(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }

    #[inline]
    pub fn elapsed_ms(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.0
    }
}

/// Structured debug logger for placement (`TRACE`) and animation (`FRAME`) events.
///
/// The hot-path `is_enabled()` check is a single relaxed atomic load so disabled
/// tracing has effectively zero overhead on animation frames.
pub struct Tracer {
    enabled: AtomicBool,
    sink: Mutex<Option<TraceSink>>,
    origin: Instant,
}

impl Tracer {
    /// Create a disabled no-op tracer.
    pub fn disabled() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            sink: Mutex::new(None),
            origin: Instant::now(),
        }
    }

    /// Create a tracer writing JSONL lines to stderr.
    pub fn to_stderr(enabled: bool) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
            sink: Mutex::new(Some(TraceSink::Stderr)),
            origin: Instant::now(),
        }
    }

    /// Create an enabled tracer appending JSONL lines to `path`.
    pub fn to_file<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            enabled: AtomicBool::new(true),
            sink: Mutex::new(Some(TraceSink::File(BufWriter::new(file)))),
            origin: Instant::now(),
        })
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    #[inline]
    pub fn now_us(&self) -> i64 {
        self.origin.elapsed().as_micros() as i64
    }

    #[inline]
    pub fn now_secs(&self) -> f64 {
        self.origin.elapsed().as_secs_f64()
    }

    /// Emit a `TRACE` event with `phase` merged into `fields`.
    pub fn trace(&self, phase: &str, fields: Value) {
        if !self.is_enabled() {
            return;
        }
        self.write_trace_value(phase, fields);
    }

    /// Emit a `TRACE` event lazily, avoiding `serde_json::Value` allocation when disabled.
    #[inline]
    pub fn trace_with(&self, phase: &str, build: impl FnOnce() -> Value) {
        if !self.is_enabled() {
            return;
        }
        self.write_trace_value(phase, build());
    }

    fn write_trace_value(&self, phase: &str, fields: Value) {
        let payload = match fields {
            Value::Object(mut map) => {
                map.insert("phase".to_string(), Value::String(phase.to_string()));
                Value::Object(map)
            }
            other => {
                let mut map = Map::new();
                map.insert("phase".to_string(), Value::String(phase.to_string()));
                map.insert("data".to_string(), other);
                Value::Object(map)
            }
        };
        self.write_line("TRACE", &payload);
    }

    /// Emit a `FRAME` event for an animation beat.
    #[allow(clippy::needless_pass_by_value)]
    pub fn frame(&self, fields: Value) {
        if !self.is_enabled() {
            return;
        }
        self.write_line("FRAME", &fields);
    }

    /// Emit a `FRAME` event lazily, avoiding `serde_json::Value` allocation when disabled.
    #[inline]
    pub fn frame_with(&self, build: impl FnOnce() -> Value) {
        if !self.is_enabled() {
            return;
        }
        let fields = build();
        self.write_line("FRAME", &fields);
    }

    /// Flush buffered file output if any.
    pub fn flush(&self) {
        if !self.is_enabled() {
            return;
        }
        let mut guard = self.sink.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(TraceSink::File(writer)) = guard.as_mut() {
            let _ = writer.flush();
        }
    }

    fn write_line(&self, kind: &str, payload: &Value) {
        let line = format_log_line(self.now_secs(), kind, payload);
        let mut guard = self.sink.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            Some(TraceSink::Stderr) => {
                let _ = writeln!(io::stderr(), "{line}");
            }
            Some(TraceSink::File(writer)) => {
                let _ = writeln!(writer, "{line}");
            }
            None => {}
        }
    }
}

/// Pure log line formatter matching `tools/analyze-logs.py`.
pub fn format_log_line(timestamp_secs: f64, kind: &str, payload: &Value) -> String {
    let json = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    format!("{timestamp_secs:.6} wws: {kind} {json}")
}
