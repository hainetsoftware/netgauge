use std::time::Duration;

#[derive(Debug, Clone, Copy)]
pub struct ProcessLimits {
    pub startup_timeout: Option<Duration>,
    pub stall_timeout: Option<Duration>,
    pub overall_timeout: Duration,
}

pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
pub const NEARBY_TIMEOUT: Duration = Duration::from_secs(20);
pub const RUN_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
pub const RUN_STALL_TIMEOUT: Duration = Duration::from_secs(25);
pub const RUN_OVERALL_TIMEOUT: Duration = Duration::from_secs(180);
pub const FINAL_PIPE_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
pub const CANCEL_GRACE_TIMEOUT: Duration = Duration::from_secs(3);

/// Incremental byte line framer supporting split reads, CRLF/LF, overlong line
/// discarding through newline, and non-terminated final line at EOF.
pub struct LineFramer {
    buf: Vec<u8>,
    max_line_bytes: usize,
    discarding_overlong: bool,
    overlong_prefix: Vec<u8>,
}

#[derive(Debug)]
pub enum FramedLine {
    Line(Vec<u8>),
    Overlong { prefix: Vec<u8> },
}

impl LineFramer {
    pub fn new(max_line_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_line_bytes,
            discarding_overlong: false,
            overlong_prefix: Vec::new(),
        }
    }

    pub fn push_chunk(&mut self, chunk: &[u8]) -> Vec<FramedLine> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < chunk.len() {
            if self.discarding_overlong {
                if let Some(pos) = chunk[i..].iter().position(|&b| b == b'\n') {
                    let prefix = std::mem::take(&mut self.overlong_prefix);
                    self.discarding_overlong = false;
                    out.push(FramedLine::Overlong { prefix });
                    i += pos + 1;
                } else {
                    break;
                }
            } else if let Some(pos) = chunk[i..].iter().position(|&b| b == b'\n') {
                let slice = &chunk[i..i + pos];
                if self.buf.len().saturating_add(slice.len()) > self.max_line_bytes {
                    let mut prefix = std::mem::take(&mut self.buf);
                    let take_more = 256usize.saturating_sub(prefix.len());
                    if take_more > 0 {
                        prefix.extend_from_slice(&slice[..slice.len().min(take_more)]);
                    }
                    out.push(FramedLine::Overlong { prefix });
                } else {
                    let mut line = std::mem::take(&mut self.buf);
                    line.extend_from_slice(slice);
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    out.push(FramedLine::Line(line));
                }
                i += pos + 1;
            } else {
                let rem = &chunk[i..];
                if self.buf.len().saturating_add(rem.len()) > self.max_line_bytes {
                    let mut prefix = std::mem::take(&mut self.buf);
                    let take_more = 256usize.saturating_sub(prefix.len());
                    if take_more > 0 {
                        prefix.extend_from_slice(&rem[..rem.len().min(take_more)]);
                    }
                    self.overlong_prefix = prefix;
                    self.discarding_overlong = true;
                } else {
                    self.buf.extend_from_slice(rem);
                }
                break;
            }
        }
        out
    }

    pub fn finish(&mut self) -> Option<FramedLine> {
        if self.discarding_overlong {
            self.discarding_overlong = false;
            let prefix = std::mem::take(&mut self.overlong_prefix);
            return Some(FramedLine::Overlong { prefix });
        }
        if self.buf.is_empty() {
            return None;
        }
        let mut line = std::mem::take(&mut self.buf);
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        Some(FramedLine::Line(line))
    }
}

pub struct BoundedCapture {
    pub bytes: Vec<u8>,
    pub cap: usize,
    pub exceeded: bool,
}

impl BoundedCapture {
    pub fn new(cap: usize) -> Self {
        Self {
            bytes: Vec::new(),
            cap,
            exceeded: false,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        if self.exceeded {
            return;
        }
        if self.bytes.len().saturating_add(chunk.len()) > self.cap {
            self.exceeded = true;
            self.bytes.clear();
            return;
        }
        self.bytes.extend_from_slice(chunk);
    }
}

/// Bounded stderr line framer with fixed 16 KiB total diagnostic retention.
pub struct BoundedStderrLines {
    framer: LineFramer,
    retained_bytes: usize,
    max_retained_bytes: usize,
}

impl BoundedStderrLines {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            framer: LineFramer::new(4096),
            retained_bytes: 0,
            max_retained_bytes: max_bytes,
        }
    }

    pub fn push_chunk<F>(&mut self, chunk: &[u8], mut on_line: F)
    where
        F: FnMut(&str),
    {
        for framed in self.framer.push_chunk(chunk) {
            if let FramedLine::Line(line) = framed {
                self.emit_line(&line, &mut on_line);
            }
        }
    }

    pub fn finish<F>(&mut self, mut on_line: F)
    where
        F: FnMut(&str),
    {
        if let Some(FramedLine::Line(line)) = self.framer.finish() {
            self.emit_line(&line, &mut on_line);
        }
    }

    fn emit_line<F>(&mut self, line: &[u8], on_line: &mut F)
    where
        F: FnMut(&str),
    {
        let text = String::from_utf8_lossy(line);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.retained_bytes.saturating_add(trimmed.len()) <= self.max_retained_bytes {
            self.retained_bytes += trimmed.len();
            on_line(trimmed);
        } else {
            // Keep rolling bounded retention window so late error lines still register.
            self.retained_bytes = trimmed.len().min(self.max_retained_bytes);
            on_line(trimmed);
        }
    }
}
