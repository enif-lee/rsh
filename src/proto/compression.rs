/// One generation's output as a raw deflate stream: its history spans
/// everything sent before, so a small screen update costs a few bytes.
/// Each `push` ends on a sync flush, so the client can show all of it once
/// it has those bytes. The level may change between pushes (`set_level`).
/// zlib-rs, not miniz_oxide: its SIMD level 9 is 4 to 5 times faster on a
/// full screen of colours (39 MB/s against 8), for the same bytes.
pub struct Deflater {
    /// None while parked (`park`).
    z: Option<flate2::Compress>,
    level: u8,
    /// The last `WINDOW_BYTES` of input: a compressor at another level
    /// starts from them.
    history: Vec<u8>,
}

/// Deflate's window: as far back as a match can reach.
const WINDOW_BYTES: usize = 32 * 1024;

/// Deflate where the link limits the screen or output compresses well: a
/// third smaller than `FAST_LEVEL` on a dashboard.
pub const SMALL_LEVEL: u8 = 9;
/// Deflate elsewhere: 4 to 5 times faster than `SMALL_LEVEL` on a full
/// screen of colours (177 MB/s) for a sixth more bytes.
pub const FAST_LEVEL: u8 = 2;

impl Default for Deflater {
    fn default() -> Self {
        Deflater::new(FAST_LEVEL)
    }
}

impl Deflater {
    pub fn new(level: u8) -> Self {
        Deflater { z: Some(flate2::Compress::new(flate2::Compression::new(level.into()), false)), level, history: Vec::new() }
    }

    /// Lets the compressor go while output is quiet (its state is a few
    /// hundred KB a session); the next push starts one from the history,
    /// as a level change does.
    pub fn park(&mut self) {
        self.z = None;
    }

    /// A compressor at `level` that goes on from the history.
    fn start(level: u8, history: &[u8]) -> Option<flate2::Compress> {
        let mut z = flate2::Compress::new(flate2::Compression::new(level.into()), false);
        z.set_dictionary(history).ok().map(|_| z)
    }

    /// The level for the pushes from now on. A new compressor with the last
    /// window of input as its dictionary: each push ended on a sync flush,
    /// so its blocks go on the same raw stream, and the client's history
    /// holds the same window. (flate2's set_level fails on zlib-rs between
    /// levels of different kinds: its flush gets no output buffer.)
    pub fn level(&self) -> u8 {
        self.level
    }

    pub fn set_level(&mut self, level: u8) {
        if level == self.level {
            return;
        }
        let dict = &self.history[self.history.len().saturating_sub(WINDOW_BYTES)..];
        if let Some(z) = Self::start(level, dict) {
            self.z = Some(z);
            self.level = level;
        }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len().min(8192) + bytes.len() / 8 + 64);
        if self.z.is_none() {
            let dict = &self.history[self.history.len().saturating_sub(WINDOW_BYTES)..];
            self.z = Self::start(self.level, dict)
                .or_else(|| Some(flate2::Compress::new(flate2::Compression::new(self.level.into()), false)));
        }
        let z = self.z.as_mut().expect("deflate initialized");
        let start = z.total_in();
        loop {
            let read = (z.total_in() - start) as usize;
            // In memory, raw deflate: nothing to fail on.
            z.compress_vec(&bytes[read..], &mut out, flate2::FlushCompress::Sync).expect("deflate");
            // Done once all is in and the flush had room to end.
            if (z.total_in() - start) as usize == bytes.len() && out.len() < out.capacity() {
                break;
            }
            out.reserve(out.capacity().max(64));
        }
        // Keep the trailing WINDOW_BYTES of input with 2x slack to amortize
        // compaction and avoid a 32 KiB memmove on every small push.
        if bytes.len() >= WINDOW_BYTES {
            self.history.clear();
            self.history.extend_from_slice(&bytes[bytes.len() - WINDOW_BYTES..]);
        } else {
            self.history.extend_from_slice(bytes);
            if self.history.len() > WINDOW_BYTES * 2 {
                let drop = self.history.len() - WINDOW_BYTES;
                self.history.drain(..drop);
            }
        }
        out
    }
}

/// The client's end of a `Deflater` (reuses a 64 KiB scratch buffer on zlib-rs).
pub struct Inflater {
    z: flate2::Decompress,
    buf: Vec<u8>,
}

impl Default for Inflater {
    fn default() -> Self {
        Inflater {
            z: flate2::Decompress::new(false),
            buf: vec![0u8; 64 * 1024],
        }
    }
}

/// Upper bound on decompressed bytes produced by a single `Inflater::push`
/// call so a malformed/adversarial stream cannot trigger unbounded allocation.
const MAX_INFLATE_OUT: usize = 16 * 1024 * 1024;

impl Inflater {
    /// The output for the next bytes of the stream; None if it is broken or
    /// exceeds `MAX_INFLATE_OUT`.
    pub fn push(&mut self, mut bytes: &[u8]) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let before_in = self.z.total_in();
            let before_out = self.z.total_out();
            let status = self
                .z
                .decompress(bytes, &mut self.buf, flate2::FlushDecompress::Sync)
                .ok()?;
            let consumed = (self.z.total_in() - before_in) as usize;
            let written = (self.z.total_out() - before_out) as usize;
            if out.len().saturating_add(written) > MAX_INFLATE_OUT {
                return None;
            }
            out.extend_from_slice(&self.buf[..written]);
            bytes = &bytes[consumed..];
            match status {
                flate2::Status::StreamEnd => return None,
                flate2::Status::Ok => {
                    if bytes.is_empty() && written < self.buf.len() {
                        return Some(out);
                    }
                    if consumed == 0 && written == 0 {
                        return Some(out);
                    }
                }
                flate2::Status::BufError => {
                    if bytes.is_empty() && written < self.buf.len() {
                        return Some(out);
                    }
                    if consumed == 0 && written == 0 {
                        return Some(out);
                    }
                }
            }
        }
    }
}
