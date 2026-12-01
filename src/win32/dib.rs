//! Shared thread-local GDI DIB surface and DWM vsync pacer.
//!
//! Centralizes top-down 32-bit BGRA `CreateDIBSection` ownership, checked byte
//! budgets, `SelectObject` validation, `GdiFlush` synchronization, scoped pixel
//! access (preventing live-slice aliasing across GDI calls), and strict
//! deselect-before-delete cleanup order.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
};

/// Default upper bound for a single 32-bit BGRA DIB surface (128 MiB).
///
/// Covers dual-4K overlay unions (~66 MiB) with headroom while preventing
/// pathological windows (e.g. 16384x16384 = 1 GiB) from exhausting memory.
pub(crate) const DEFAULT_MAX_DIB_BYTES: usize = 128 * 1024 * 1024;

/// RAII guard for a screen DC acquired via `GetDC(HWND::default())`.
struct ScreenDcGuard(HDC);

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` was returned by `GetDC(HWND::default())` and has
            // not been released yet.
            unsafe {
                let _ = ReleaseDC(HWND::default(), self.0);
            }
        }
    }
}

/// RAII guard for a memory DC created via `CreateCompatibleDC`.
struct MemDcGuard(HDC);

impl Drop for MemDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` was created by `CreateCompatibleDC` and owns no
            // custom selected GDI object when dropped.
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

/// RAII guard for an `HBITMAP` created via `CreateDIBSection`.
struct BitmapGuard(HBITMAP);

impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned bitmap that is not selected into any DC.
            unsafe {
                let _ = DeleteObject(self.0);
            }
        }
    }
}

/// Owned, thread-local top-down 32-bit BGRA DIB section selected into a memory DC.
///
/// Enforces:
/// - Checked dimensions and byte budget (`width * height * 4 <= max_bytes`).
/// - Checked `SelectObject` (rejecting `HGDI_ERROR` / null).
/// - `GdiFlush` synchronization before any CPU read/write slice is constructed,
///   with borrows scoped tightly to each call so GDI writes (e.g. `PrintWindow`)
///   never alias a live Rust slice.
/// - Strict cleanup order on drop: deselect bitmap -> delete bitmap -> delete DC.
pub(crate) struct OwnedDib {
    hdc: HDC,
    bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    bits: *mut u8,
    width: u32,
    height: u32,
    byte_len: usize,
}

impl OwnedDib {
    /// Allocates a top-down 32-bit BGRA DIB of `width x height` pixels, bounded
    /// by `max_bytes`.
    pub(crate) fn new(width: u32, height: u32, max_bytes: usize) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let w_i32 = i32::try_from(width).ok()?;
        let h_i32 = i32::try_from(height).ok()?;
        let byte_len = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        if byte_len > max_bytes {
            return None;
        }

        // SAFETY: Passing a null HWND to `GetDC` retrieves the primary screen DC
        // for creating a compatible memory DC; wrapped in `ScreenDcGuard`.
        let screen_dc = ScreenDcGuard(unsafe { GetDC(HWND::default()) });
        let base_dc = if screen_dc.0.is_invalid() {
            HDC::default()
        } else {
            screen_dc.0
        };

        // SAFETY: `base_dc` is either a valid screen DC or null (screen compatible).
        let mem_dc = MemDcGuard(unsafe { CreateCompatibleDC(base_dc) });
        if mem_dc.0.is_invalid() {
            return None;
        }
        // Release the screen DC as soon as the compatible memory DC exists.
        drop(screen_dc);

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w_i32,
                // Negative height produces a top-down DIB matching screen scanline order.
                biHeight: -h_i32,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut raw_bits: *mut c_void = ptr::null_mut();
        // SAFETY: `mem_dc.0` is valid, `bmi` is properly initialized, and `raw_bits`
        // receives the OS-allocated backing memory valid for the lifetime of `bitmap`.
        let bitmap = BitmapGuard(
            unsafe {
                CreateDIBSection(
                    mem_dc.0,
                    &bmi,
                    DIB_RGB_COLORS,
                    &mut raw_bits,
                    HANDLE::default(),
                    0,
                )
            }
            .ok()?,
        );
        if bitmap.0.is_invalid() || raw_bits.is_null() {
            return None;
        }

        // SAFETY: Both `mem_dc.0` and `bitmap.0` are valid owned GDI handles on this thread.
        let old_bitmap = unsafe { SelectObject(mem_dc.0, HGDIOBJ(bitmap.0 .0)) };
        if old_bitmap.is_invalid() {
            return None;
        }

        // Transfer ownership from temporary guards into `Self` without running their drops.
        let hdc = mem_dc.0;
        let bmp = bitmap.0;
        std::mem::forget(mem_dc);
        std::mem::forget(bitmap);

        Some(Self {
            hdc,
            bitmap: bmp,
            old_bitmap,
            bits: raw_bits.cast::<u8>(),
            width,
            height,
            byte_len,
        })
    }

    /// Returns the memory DC owning this DIB.
    ///
    /// Takes `&mut self` to discourage holding an active `flush_and_bytes(&self)`
    /// slice across GDI mutations into `hdc`. Callers must not retain the
    /// returned `HDC` across subsequent slice borrows.
    #[inline]
    pub(crate) fn hdc(&mut self) -> HDC {
        self.hdc
    }

    #[inline]
    pub(crate) fn width(&self) -> u32 {
        self.width
    }

    #[inline]
    pub(crate) fn height(&self) -> u32 {
        self.height
    }

    /// Flushes any queued GDI drawing into this DIB and returns a short-lived
    /// read-only view of the backing BGRA bytes.
    #[inline]
    pub(crate) fn flush_and_bytes(&self) -> &[u8] {
        // SAFETY: `GdiFlush` flushes the calling thread's GDI batch queue so
        // preceding GDI operations (such as `PrintWindow`) are visible to CPU reads.
        // `self.bits` points to `self.byte_len` initialized bytes allocated by
        // `CreateDIBSection` and stays live for `&self`.
        unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts(self.bits, self.byte_len)
        }
    }

    /// Flushes any queued GDI operations and returns a short-lived mutable view
    /// of the backing BGRA bytes.
    #[inline]
    pub(crate) fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: `&mut self` guarantees exclusive access to the DIB backing store,
        // `GdiFlush` ensures no queued GDI writes race with CPU writes, and
        // `self.bits` covers `self.byte_len` valid bytes.
        unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts_mut(self.bits, self.byte_len)
        }
    }

    /// Flushes any queued GDI operations and returns a mutable view of the
    /// backing 32-bit BGRA pixels.
    #[inline]
    pub(crate) fn pixels_u32_mut(&mut self) -> &mut [u32] {
        let len_u32 = self.byte_len / 4;
        // SAFETY: `CreateDIBSection` allocates page-aligned memory (satisfying
        // `align_of::<u32>()`), `self.byte_len == len_u32 * 4`, `&mut self`
        // guarantees exclusivity, and `GdiFlush` synchronizes GDI before CPU writes.
        unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts_mut(self.bits.cast::<u32>(), len_u32)
        }
    }

    /// Zeroes all pixels in the DIB (fully transparent premultiplied BGRA).
    #[inline]
    pub(crate) fn clear_all(&mut self) {
        self.bytes_mut().fill(0);
    }
}

impl Drop for OwnedDib {
    fn drop(&mut self) {
        // SAFETY: All three handles were created together on this thread and are
        // released in the mandatory GDI order: restore previous bitmap into DC,
        // delete the now-deselected DIB, then delete the memory DC.
        unsafe {
            if !self.hdc.is_invalid() && !self.old_bitmap.is_invalid() {
                let _ = SelectObject(self.hdc, self.old_bitmap);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap);
            }
            if !self.hdc.is_invalid() {
                let _ = DeleteDC(self.hdc);
            }
        }
    }
}

/// Tracks `DwmFlush` cadence so animations stay locked to monitor VBlank
/// (60 / 120 / 144 / 240 Hz) without ever spinning if `DwmFlush` returns
/// immediately (e.g. headless/RDP sessions) or falsely stalling on a single
/// close-to-vblank return.
#[derive(Debug, Default)]
pub(crate) struct VsyncPacer {
    consecutive_fast: u8,
}

impl VsyncPacer {
    pub(crate) const fn new() -> Self {
        Self {
            consecutive_fast: 0,
        }
    }

    /// Records the observed elapsed duration of a `DwmFlush()` call (or `None`
    /// if it returned an error) and returns the fallback sleep duration if any.
    pub(crate) fn fallback_sleep_for(&mut self, dwm_elapsed: Option<Duration>) -> Option<Duration> {
        match dwm_elapsed {
            None => {
                self.consecutive_fast = 0;
                Some(Duration::from_millis(8))
            }
            Some(dt) if dt < Duration::from_millis(1) => {
                self.consecutive_fast = self.consecutive_fast.saturating_add(1);
                if self.consecutive_fast >= 3 {
                    Some(Duration::from_millis(8))
                } else {
                    None
                }
            }
            Some(_) => {
                self.consecutive_fast = 0;
                None
            }
        }
    }

    /// Waits for the next DWM composition frame (with automatic spin protection).
    pub(crate) fn wait(&mut self) {
        let t0 = Instant::now();
        // SAFETY: `DwmFlush` has no pointer/handle preconditions and simply waits
        // until the next DWM composition vblank (or returns an HRESULT if DWM is off).
        let ok = unsafe { DwmFlush().is_ok() };
        let elapsed = if ok { Some(t0.elapsed()) } else { None };
        if let Some(sleep_dur) = self.fallback_sleep_for(elapsed) {
            thread::sleep(sleep_dur);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_dib_enforces_budget_and_roundtrips_pixels() {
        assert!(OwnedDib::new(0, 10, DEFAULT_MAX_DIB_BYTES).is_none());
        assert!(OwnedDib::new(10, 0, DEFAULT_MAX_DIB_BYTES).is_none());
        // 16384 * 16384 * 4 = 1 GiB exceeds 128 MiB default budget.
        assert!(OwnedDib::new(16384, 16384, DEFAULT_MAX_DIB_BYTES).is_none());

        let mut dib = OwnedDib::new(16, 8, DEFAULT_MAX_DIB_BYTES).expect("small DIB succeeds");
        assert_eq!(dib.width(), 16);
        assert_eq!(dib.height(), 8);
        assert_eq!(dib.byte_len, 16 * 8 * 4);

        dib.clear_all();
        assert!(dib.flush_and_bytes().iter().all(|&b| b == 0));

        dib.pixels_u32_mut()[0] = 0xFF112233;
        assert_eq!(&dib.flush_and_bytes()[0..4], &[0x33, 0x22, 0x11, 0xFF]);
    }

    #[test]
    fn vsync_pacer_avoids_single_frame_false_stall_and_catches_spin() {
        let mut pacer = VsyncPacer::new();
        assert_eq!(
            pacer.fallback_sleep_for(Some(Duration::from_micros(300))),
            None
        );
        assert_eq!(
            pacer.fallback_sleep_for(Some(Duration::from_millis(6))),
            None
        );
        assert_eq!(
            pacer.fallback_sleep_for(Some(Duration::from_micros(200))),
            None
        );
        assert_eq!(
            pacer.fallback_sleep_for(Some(Duration::from_micros(200))),
            None
        );
        assert!(pacer
            .fallback_sleep_for(Some(Duration::from_micros(200)))
            .is_some());
        assert!(pacer.fallback_sleep_for(None).is_some());
    }
}
