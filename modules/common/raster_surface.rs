//! Retained-surface assembly for `VideoRaster` consumers that need whole
//! frames: still and video encoders, and the `frame_assemble` module.
//!
//! A `VideoRaster` frame arrives as regions, either full-width bands that tile
//! the surface top to bottom, or damage rectangles that update a retained
//! surface (fluxor `abi::contracts::video_raster`; `av_capability_surface.md`
//! §1.3). The consumer decodes each header and admits it through the
//! contract's `Header::decode` and `Frames::admit`, which enforce the frame
//! rules. This core then does the part the contract leaves to the consumer:
//! it places the region's pixel bytes into the retained surface as they
//! arrive, whatever way the reads split them, and records the frame's damage.
//!
//! It knows nothing of the header's byte layout (the module owns that, through
//! the contract), so it stays free of the fluxor crates and mounts in the
//! combined `modules/common` gate build. It is pure, allocation-free, and uses
//! 32-bit arithmetic only (`tools/ci/pic_link_check.sh`).
//!
//! **Damage.** The core records the bounding rectangle of every region
//! admitted in the current frame: a fact about the input, carrying no encoder
//! policy. A frame of tiling bands reports the whole surface. What an encoder
//! does with the rectangle (encode it, skip unchanged blocks, choose an APNG
//! sub-frame) is that encoder's decision, made from its own specification.

/// A rectangle in surface pixels: `x0..x1` × `y0..y1`, half-open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x0: u16,
    pub y0: u16,
    pub x1: u16,
    pub y1: u16,
}

impl Rect {
    /// The rectangle of a region at `(x, y)` of extent `w × h`. The caller has
    /// admitted the region, so it lies inside a surface whose extent fits u16.
    pub const fn of(x: u16, y: u16, w: u16, h: u16) -> Rect {
        Rect {
            x0: x,
            y0: y,
            x1: x + w,
            y1: y + h,
        }
    }

    /// The smallest rectangle covering both.
    pub const fn union(self, other: Rect) -> Rect {
        Rect {
            x0: if self.x0 < other.x0 {
                self.x0
            } else {
                other.x0
            },
            y0: if self.y0 < other.y0 {
                self.y0
            } else {
                other.y0
            },
            x1: if self.x1 > other.x1 {
                self.x1
            } else {
                other.x1
            },
            y1: if self.y1 > other.y1 {
                self.y1
            } else {
                other.y1
            },
        }
    }

    pub const fn width(&self) -> u16 {
        self.x1 - self.x0
    }

    pub const fn height(&self) -> u16 {
        self.y1 - self.y0
    }
}

/// Why the core refuses a surface or region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceError {
    /// A zero extent or zero bytes per pixel.
    Empty,
    /// The surface's byte length does not fit in 32 bits.
    TooLarge,
    /// The caller's buffer is shorter than the surface.
    BufferTooSmall,
    /// A region begun with no surface, or outside it. `Frames::admit` refuses
    /// these first; the core checks again rather than index out of bounds.
    OutsideSurface,
}

/// Places admitted regions' pixels into one retained surface.
///
/// The surface bytes live in a buffer the caller owns and passes to `write`
/// (a module's heap allocation, a test's `Vec`). The surface is tightly packed:
/// row `r` starts at byte `r × w × bpp`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceAssembler {
    surface_w: u16,
    surface_h: u16,
    bpp: u8,
    /// Row stride in bytes.
    stride: u32,
    // ── the region in progress ──
    rx: u16,
    ry: u16,
    rw: u16,
    rh: u16,
    /// Region row being filled, from 0.
    row: u16,
    /// Bytes of that row already written.
    row_bytes: u32,
    /// Bytes still owed to the region.
    remaining: u32,
    /// Damage of the frame in progress; `None` before its first region.
    damage: Option<Rect>,
}

impl Default for SurfaceAssembler {
    fn default() -> Self {
        Self::new()
    }
}

impl SurfaceAssembler {
    /// No surface yet.
    pub const fn new() -> Self {
        Self {
            surface_w: 0,
            surface_h: 0,
            bpp: 0,
            stride: 0,
            rx: 0,
            ry: 0,
            rw: 0,
            rh: 0,
            row: 0,
            row_bytes: 0,
            remaining: 0,
            damage: None,
        }
    }

    /// Bytes a surface of `w × h` at `bpp` bytes a pixel occupies, or why it
    /// cannot be held.
    pub const fn surface_len(w: u16, h: u16, bpp: u8) -> Result<u32, SurfaceError> {
        if w == 0 || h == 0 || bpp == 0 {
            return Err(SurfaceError::Empty);
        }
        let stride = match (w as u32).checked_mul(bpp as u32) {
            Some(s) => s,
            None => return Err(SurfaceError::TooLarge),
        };
        match stride.checked_mul(h as u32) {
            Some(n) => Ok(n),
            None => Err(SurfaceError::TooLarge),
        }
    }

    /// Start a surface: the caller has seen `Admitted::new_surface` and holds
    /// a buffer of at least `surface_len` bytes. Any region in progress is
    /// dropped. The buffer's previous contents are the caller's to clear.
    pub fn begin_surface(
        &mut self,
        w: u16,
        h: u16,
        bpp: u8,
        buffer_len: usize,
    ) -> Result<u32, SurfaceError> {
        let len = Self::surface_len(w, h, bpp)?;
        if buffer_len < len as usize {
            return Err(SurfaceError::BufferTooSmall);
        }
        *self = Self::new();
        self.surface_w = w;
        self.surface_h = h;
        self.bpp = bpp;
        self.stride = w as u32 * bpp as u32;
        Ok(len)
    }

    /// The surface in use: `(w, h, bytes per pixel)`, or `None`.
    pub const fn surface(&self) -> Option<(u16, u16, u8)> {
        if self.bpp == 0 {
            None
        } else {
            Some((self.surface_w, self.surface_h, self.bpp))
        }
    }

    /// Start an admitted region. `frame_start` is `Admitted::frame_start`: it
    /// clears the recorded damage. A region still owed bytes is abandoned.
    pub fn begin_region(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        frame_start: bool,
    ) -> Result<u32, SurfaceError> {
        if self.bpp == 0 {
            return Err(SurfaceError::OutsideSurface);
        }
        if w == 0 || h == 0 {
            return Err(SurfaceError::Empty);
        }
        if x as u32 + w as u32 > self.surface_w as u32
            || y as u32 + h as u32 > self.surface_h as u32
        {
            return Err(SurfaceError::OutsideSurface);
        }
        if frame_start {
            self.damage = None;
        }
        let rect = Rect::of(x, y, w, h);
        self.damage = Some(match self.damage {
            Some(d) => d.union(rect),
            None => rect,
        });
        self.rx = x;
        self.ry = y;
        self.rw = w;
        self.rh = h;
        self.row = 0;
        self.row_bytes = 0;
        // Fits: the region lies inside a surface whose length fits u32.
        self.remaining = w as u32 * self.bpp as u32 * h as u32;
        Ok(self.remaining)
    }

    /// Bytes the region in progress still owes; 0 when it is complete.
    pub const fn remaining(&self) -> u32 {
        self.remaining
    }

    /// Copy as much of `data` as the region still owes into `surface`,
    /// returning the bytes consumed. Bytes past the region's end are left for
    /// the caller (they begin the next record's header). The placement is
    /// independent of how the region's bytes are split across calls.
    pub fn write(&mut self, surface: &mut [u8], data: &[u8]) -> usize {
        let region_row_len = self.rw as u32 * self.bpp as u32;
        let mut used = 0usize;
        while self.remaining > 0 && used < data.len() {
            let in_row = region_row_len - self.row_bytes;
            let avail = (data.len() - used) as u32;
            let n = if in_row < avail { in_row } else { avail };
            let start = (self.ry as u32 + self.row as u32) * self.stride
                + self.rx as u32 * self.bpp as u32
                + self.row_bytes;
            let (s, e) = (start as usize, (start + n) as usize);
            let Some(dst) = surface.get_mut(s..e) else {
                // The buffer shrank under the caller's feet: stop, owing bytes.
                return used;
            };
            dst.copy_from_slice(&data[used..used + n as usize]);
            used += n as usize;
            self.remaining -= n;
            self.row_bytes += n;
            if self.row_bytes == region_row_len {
                self.row_bytes = 0;
                self.row += 1;
            }
        }
        used
    }

    /// The bounding rectangle of the regions admitted so far in this frame.
    pub const fn damage(&self) -> Option<Rect> {
        self.damage
    }
}
