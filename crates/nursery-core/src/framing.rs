//! Strict JSONL framing for the pi RPC byte stream.
//!
//! Records end at LF (`\n`) only. A carriage return directly before the LF is
//! stripped. Unicode line and paragraph separators (U+2028, U+2029) are
//! multi-byte UTF-8 sequences and never match the LF byte, so they stay inside
//! records. Input may arrive in arbitrary chunks; an incomplete trailing line
//! is buffered until its LF arrives.
//!
//! The framer counts every byte it is given (including non-JSON lines and the
//! buffered partial line) so the caller can resume a byte stream at
//! [`Framer::offset`] without losing or duplicating bytes.

/// One complete line from the stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Stream offset of the first byte of the line.
    pub start: u64,
    /// Stream offset just after the terminating LF.
    pub end: u64,
    /// Line content without the LF and without a trailing CR.
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct Framer {
    buf: Vec<u8>,
    /// Offset of `buf[0]` in the stream.
    buf_start: u64,
}

impl Framer {
    /// Starts framing a stream whose first byte given to [`push`](Self::push)
    /// is at `offset`.
    pub fn new(offset: u64) -> Self {
        Self {
            buf: Vec::new(),
            buf_start: offset,
        }
    }

    /// Total stream offset after every byte pushed so far, including a
    /// buffered partial line. Resume reading the stream from here.
    pub fn offset(&self) -> u64 {
        self.buf_start + self.buf.len() as u64
    }

    /// Bytes of an incomplete trailing line.
    pub fn pending(&self) -> &[u8] {
        &self.buf
    }

    /// Feeds bytes and returns every line they complete.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Frame> {
        let mut frames = Vec::new();
        let mut scan_from = self.buf.len();
        self.buf.extend_from_slice(chunk);
        let mut consumed = 0usize;
        while let Some(pos) = self.buf[scan_from..].iter().position(|&b| b == b'\n') {
            let lf = scan_from + pos;
            let mut line = &self.buf[consumed..lf];
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            frames.push(Frame {
                start: self.buf_start + consumed as u64,
                end: self.buf_start + lf as u64 + 1,
                bytes: line.to_vec(),
            });
            consumed = lf + 1;
            scan_from = consumed;
        }
        if consumed > 0 {
            self.buf.drain(..consumed);
            self.buf_start += consumed as u64;
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(frames: &[Frame]) -> Vec<String> {
        frames
            .iter()
            .map(|f| String::from_utf8(f.bytes.clone()).unwrap())
            .collect()
    }

    #[test]
    fn splits_on_lf_and_strips_cr() {
        let mut f = Framer::new(0);
        let out = f.push(b"{\"a\":1}\r\n{\"b\":2}\n");
        assert_eq!(lines(&out), vec!["{\"a\":1}", "{\"b\":2}"]);
        assert_eq!(out[0].start, 0);
        assert_eq!(out[0].end, 9);
        assert_eq!(out[1].start, 9);
        assert_eq!(f.offset(), 17);
    }

    #[test]
    fn unicode_separators_are_not_boundaries() {
        let mut f = Framer::new(0);
        let text = "{\"t\":\"a\u{2028}b\u{2029}c\"}\n";
        let out = f.push(text.as_bytes());
        assert_eq!(out.len(), 1);
        let v: serde_json::Value = serde_json::from_slice(&out[0].bytes).unwrap();
        assert_eq!(v["t"], "a\u{2028}b\u{2029}c");
    }

    #[test]
    fn partial_reads_byte_by_byte() {
        let input = "{\"x\":\"é\u{2028}\"}\r\nplain text\n{\"y\":1}";
        let mut f = Framer::new(100);
        let mut out = Vec::new();
        for b in input.as_bytes() {
            out.extend(f.push(std::slice::from_ref(b)));
        }
        assert_eq!(lines(&out), vec!["{\"x\":\"é\u{2028}\"}", "plain text"]);
        assert_eq!(f.pending(), b"{\"y\":1}");
        assert_eq!(f.offset(), 100 + input.len() as u64);
        assert_eq!(out[1].end, out[1].start + "plain text\n".len() as u64);
        let rest = f.push(b"\n");
        assert_eq!(lines(&rest), vec!["{\"y\":1}"]);
    }

    #[test]
    fn empty_lines_are_frames() {
        let mut f = Framer::new(0);
        let out = f.push(b"\n\r\n");
        assert_eq!(lines(&out), vec!["", ""]);
        assert_eq!(f.offset(), 3);
    }
}
