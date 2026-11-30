use std::fmt::{self, Write as _};
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::OnceLock;
use std::time::Instant;

use log::{LevelFilter, Log, Metadata, Record};

static LOGGER: OnceLock<Logger> = OnceLock::new();

struct Logger {
    output: File,
    started: Instant,
}

pub fn init() -> io::Result<()> {
    let level = std::env::var("SOCKS_PROXY_LOG")
        .unwrap_or_else(|_| "info".into())
        .parse::<LevelFilter>()
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "SOCKS_PROXY_LOG must be off, error, warn, info, debug or trace",
            )
        })?;
    if level == LevelFilter::Off {
        return Ok(());
    }
    // Reopen rather than dup: O_NONBLOCK must not change the parent's stderr.
    let output = OpenOptions::new()
        .append(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/proc/self/fd/2")?;
    let logger = LOGGER.get_or_init(|| Logger {
        output,
        started: Instant::now(),
    });
    log::set_logger(logger).map_err(io::Error::other)?;
    log::set_max_level(level);
    Ok(())
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let mut line = Line::new();
        let _ = write!(
            line,
            "+{}ms {} {}",
            self.started.elapsed().as_millis(),
            record.level(),
            record.args()
        );
        // One bounded write; a full pipe or failed sink drops the log, not traffic.
        let _ = (&self.output).write(line.finish());
    }

    fn flush(&self) {}
}

struct Line {
    bytes: [u8; 1024],
    len: usize,
}

impl Line {
    fn new() -> Self {
        Self {
            bytes: [0; 1024],
            len: 0,
        }
    }

    fn finish(&mut self) -> &[u8] {
        self.bytes[self.len] = b'\n';
        &self.bytes[..=self.len]
    }
}

impl fmt::Write for Line {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let mut count = text.len().min(self.bytes.len() - 1 - self.len);
        while !text.is_char_boundary(count) {
            count -= 1;
        }
        self.bytes[self.len..self.len + count].copy_from_slice(&text.as_bytes()[..count]);
        self.len += count;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_long_utf8_lines_and_keeps_newline() {
        let mut line = Line::new();
        write!(line, "{}", "я".repeat(1024)).unwrap();
        let bytes = line.finish();
        assert!(bytes.len() <= 1024);
        assert!(bytes.ends_with(b"\n"));
        assert!(std::str::from_utf8(bytes).is_ok());
    }
}
