//! A decoded frame, the pull-side analogue of `media::VideoFrame`.

use std::ffi::CStr;
use std::ptr;

use crate::ffi;
use crate::logging::timestamp_to_string;
use crate::timestamp::{kNoTimestamp, Timestamp};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Unknown,
    I420,
    NV12,
    RGBA,
}

impl PixelFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            PixelFormat::Unknown => "unknown",
            PixelFormat::I420 => "I420",
            PixelFormat::NV12 => "NV12",
            PixelFormat::RGBA => "RGBA",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorSpace {
    Unknown,
    BT601,
    BT709,
    BT2020,
}

impl ColorSpace {
    pub fn as_str(self) -> &'static str {
        match self {
            ColorSpace::Unknown => "unknown",
            ColorSpace::BT601 => "bt601",
            ColorSpace::BT709 => "bt709",
            ColorSpace::BT2020 => "bt2020",
        }
    }
}

pub(crate) fn pixel_format_from_av(format: i32) -> PixelFormat {
    if format == ffi::AV_PIX_FMT_YUV420P || format == ffi::AV_PIX_FMT_YUVJ420P {
        PixelFormat::I420
    } else if format == ffi::AV_PIX_FMT_NV12 {
        PixelFormat::NV12
    } else if format == ffi::AV_PIX_FMT_RGBA {
        PixelFormat::RGBA
    } else {
        PixelFormat::Unknown
    }
}

pub(crate) fn av_format_from_pixel_format(format: PixelFormat) -> ffi::AVPixelFormat {
    match format {
        PixelFormat::I420 => ffi::AV_PIX_FMT_YUV420P,
        PixelFormat::NV12 => ffi::AV_PIX_FMT_NV12,
        PixelFormat::RGBA => ffi::AV_PIX_FMT_RGBA,
        PixelFormat::Unknown => ffi::AV_PIX_FMT_NONE,
    }
}

pub(crate) fn color_space_from_av(colorspace: ffi::AVColorSpace) -> ColorSpace {
    match colorspace {
        ffi::AVCOL_SPC_BT709 => ColorSpace::BT709,
        ffi::AVCOL_SPC_BT470BG | ffi::AVCOL_SPC_SMPTE170M | ffi::AVCOL_SPC_SMPTE240M => {
            ColorSpace::BT601
        }
        ffi::AVCOL_SPC_BT2020_NCL | ffi::AVCOL_SPC_BT2020_CL => ColorSpace::BT2020,
        _ => ColorSpace::Unknown,
    }
}

pub(crate) fn sws_matrix_for(av_colorspace: ffi::AVColorSpace) -> ffi::c_int {
    match av_colorspace {
        ffi::AVCOL_SPC_BT709 => ffi::SWS_CS_ITU709 as ffi::c_int,
        ffi::AVCOL_SPC_BT470BG => ffi::SWS_CS_ITU601 as ffi::c_int,
        ffi::AVCOL_SPC_SMPTE170M => ffi::SWS_CS_SMPTE170M as ffi::c_int,
        ffi::AVCOL_SPC_SMPTE240M => ffi::SWS_CS_SMPTE240M as ffi::c_int,
        ffi::AVCOL_SPC_BT2020_NCL | ffi::AVCOL_SPC_BT2020_CL => ffi::SWS_CS_BT2020 as ffi::c_int,
        _ => ffi::SWS_CS_DEFAULT as ffi::c_int,
    }
}

struct Storage {
    frame: *mut ffi::AVFrame,
    timestamp: Timestamp,
    duration: Timestamp,
    keyframe: bool,
}

impl Drop for Storage {
    fn drop(&mut self) {
        unsafe {
            if !self.frame.is_null() {
                ffi::av_frame_free(&mut self.frame);
            }
        }
    }
}

/// A decoded frame that owns its `AVFrame`. Moving the frame moves the
/// pointer; cloning it goes through `av_frame_clone`.
pub struct VideoFrame {
    storage: Option<Box<Storage>>,
}

unsafe impl Send for VideoFrame {}
// The decoded planes are immutable while the frame is alive, and every access
// goes through shared references, so the frame can be read from other threads.
unsafe impl Sync for VideoFrame {}

impl Default for VideoFrame {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoFrame {
    pub fn new() -> Self {
        Self { storage: None }
    }

    pub fn valid(&self) -> bool {
        self.storage.as_ref().is_some_and(|s| !s.frame.is_null())
    }

    pub fn reset(&mut self) {
        self.storage = None;
    }

    pub fn width(&self) -> i32 {
        match &self.storage {
            Some(storage) if !storage.frame.is_null() => unsafe { (*storage.frame).width },
            _ => 0,
        }
    }

    pub fn height(&self) -> i32 {
        match &self.storage {
            Some(storage) if !storage.frame.is_null() => unsafe { (*storage.frame).height },
            _ => 0,
        }
    }

    pub fn format(&self) -> PixelFormat {
        match &self.storage {
            Some(storage) if !storage.frame.is_null() => {
                pixel_format_from_av(unsafe { (*storage.frame).format })
            }
            _ => PixelFormat::Unknown,
        }
    }

    pub fn bit_depth(&self) -> i32 {
        let frame = match &self.storage {
            Some(storage) if !storage.frame.is_null() => storage.frame,
            _ => return 0,
        };
        unsafe {
            let descriptor = ffi::av_pix_fmt_desc_get((*frame).format as ffi::AVPixelFormat);
            if descriptor.is_null() || (*descriptor).nb_components == 0 {
                8
            } else {
                (*descriptor).comp[0].depth
            }
        }
    }

    pub fn timestamp(&self) -> Timestamp {
        self.storage.as_ref().map_or(kNoTimestamp, |s| s.timestamp)
    }

    pub fn duration(&self) -> Timestamp {
        self.storage.as_ref().map_or(0, |s| s.duration)
    }

    pub fn keyframe(&self) -> bool {
        self.storage.as_ref().is_some_and(|s| s.keyframe)
    }

    pub fn color_space(&self) -> ColorSpace {
        match &self.storage {
            Some(storage) if !storage.frame.is_null() => {
                color_space_from_av(unsafe { (*storage.frame).colorspace })
            }
            _ => ColorSpace::Unknown,
        }
    }

    pub fn full_range(&self) -> bool {
        match &self.storage {
            Some(storage) if !storage.frame.is_null() => unsafe {
                (*storage.frame).color_range == ffi::AVCOL_RANGE_JPEG
            },
            _ => false,
        }
    }

    pub fn num_planes(&self) -> i32 {
        if !self.valid() {
            return 0;
        }
        match self.format() {
            PixelFormat::I420 => 3,
            PixelFormat::NV12 => 2,
            PixelFormat::RGBA => 1,
            PixelFormat::Unknown => 0,
        }
    }

    pub fn plane_data(&self, plane: i32) -> *const u8 {
        if !self.valid() || plane < 0 || plane >= self.num_planes() {
            return ptr::null();
        }
        let frame = self.storage.as_ref().unwrap().frame;
        unsafe { (*frame).data[plane as usize] as *const u8 }
    }

    pub fn plane_stride(&self, plane: i32) -> i32 {
        if !self.valid() || plane < 0 || plane >= self.num_planes() {
            return 0;
        }
        let frame = self.storage.as_ref().unwrap().frame;
        unsafe { (*frame).linesize[plane as usize] }
    }

    /// The plane's bytes, including any row padding.
    ///
    /// The slice covers `plane_rows(plane) * plane_stride(plane)` bytes and is
    /// valid for as long as the frame. Row `n` starts at `n * stride`.
    pub fn plane_slice(&self, plane: i32) -> &[u8] {
        let data = self.plane_data(plane);
        let stride = self.plane_stride(plane).max(0) as usize;
        let rows = self.plane_rows(plane).max(0) as usize;
        if data.is_null() || stride == 0 || rows == 0 {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(data, stride * rows) }
    }

    pub fn plane_rows(&self, plane: i32) -> i32 {
        if !self.valid() || plane < 0 || plane >= self.num_planes() {
            return 0;
        }
        let height = self.height();
        match self.format() {
            PixelFormat::I420 | PixelFormat::NV12 => {
                if plane == 0 {
                    height
                } else {
                    (height + 1) / 2
                }
            }
            PixelFormat::RGBA => height,
            PixelFormat::Unknown => 0,
        }
    }

    pub fn clone_frame(&self) -> VideoFrame {
        if !self.valid() {
            return VideoFrame::new();
        }
        let storage = self.storage.as_ref().unwrap();
        unsafe {
            let copy = ffi::av_frame_clone(storage.frame);
            if copy.is_null() {
                return VideoFrame::new();
            }
            VideoFrame {
                storage: Some(Box::new(Storage {
                    frame: copy,
                    timestamp: storage.timestamp,
                    duration: storage.duration,
                    keyframe: storage.keyframe,
                })),
            }
        }
    }

    pub(crate) unsafe fn adopt(
        frame: *mut ffi::AVFrame,
        timestamp: Timestamp,
        duration: Timestamp,
        keyframe: bool,
    ) -> VideoFrame {
        VideoFrame {
            storage: Some(Box::new(Storage {
                frame,
                timestamp,
                duration,
                keyframe,
            })),
        }
    }

    pub(crate) fn frame_ptr(&self) -> *mut ffi::AVFrame {
        self.storage.as_ref().map_or(ptr::null_mut(), |s| s.frame)
    }

    pub fn debug_string(&self) -> String {
        if !self.valid() {
            "empty".to_string()
        } else {
            format!(
                "{}x{} {} @ {} ({} planes)",
                self.width(),
                self.height(),
                self.format().as_str(),
                timestamp_to_string(self.timestamp()),
                self.num_planes()
            )
        }
    }
}

/// swscale-backed conversion that honours the frame's colour matrix/range.
pub struct VideoFrameConverter {
    sws: *mut ffi::SwsContext,
    src_width: i32,
    src_height: i32,
    src_format: i32,
    dst_av: ffi::AVPixelFormat,
    /// Source colour matrix and range last applied to `sws`; `None` after the
    /// context is created or reconfigured.
    colorspace: Option<(ffi::AVColorSpace, ffi::AVColorRange)>,
}

unsafe impl Send for VideoFrameConverter {}

impl Default for VideoFrameConverter {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoFrameConverter {
    pub fn new() -> Self {
        Self {
            sws: ptr::null_mut(),
            src_width: 0,
            src_height: 0,
            src_format: -1,
            dst_av: ffi::AV_PIX_FMT_NONE,
            colorspace: None,
        }
    }

    pub fn convert(
        &mut self,
        src: &VideoFrame,
        dst_format: PixelFormat,
        dst: &mut VideoFrame,
        error: &mut String,
    ) -> bool {
        if !src.valid() {
            *error = "convert: source frame is empty".to_string();
            return false;
        }
        let dst_av = av_format_from_pixel_format(dst_format);
        if dst_av == ffi::AV_PIX_FMT_NONE {
            *error = "convert: unsupported destination pixel format".to_string();
            return false;
        }

        unsafe {
            let src_frame = src.frame_ptr();
            let width = (*src_frame).width;
            let height = (*src_frame).height;
            if width <= 0 || height <= 0 {
                *error = "convert: source frame has no dimensions".to_string();
                return false;
            }

            if (*src_frame).format == dst_av as i32 {
                let copy = src.clone_frame();
                if !copy.valid() {
                    *error = "convert: av_frame_clone failed".to_string();
                    return false;
                }
                *dst = copy;
                return true;
            }

            if !self.ensure_context(src, dst_av, error) {
                return false;
            }
            self.configure_colorspace(src_frame);

            // Reuse dst's frame/buffer when it already matches the output
            // geometry and format, avoiding an allocation on repeated calls.
            let reusable = dst.storage.as_ref().and_then(|storage| {
                if storage.frame.is_null() {
                    return None;
                }
                let frame = storage.frame;
                if (*frame).width == width
                    && (*frame).height == height
                    && (*frame).format == dst_av as i32
                    && ffi::av_frame_make_writable(frame) == 0
                {
                    Some(frame)
                } else {
                    None
                }
            });

            let out = if let Some(frame) = reusable {
                frame
            } else {
                let out = ffi::av_frame_alloc();
                if out.is_null() {
                    *error = "convert: av_frame_alloc failed".to_string();
                    return false;
                }
                (*out).format = dst_av as i32;
                (*out).width = width;
                (*out).height = height;
                (*out).color_range = (*src_frame).color_range;
                if ffi::av_frame_get_buffer(out, 32) < 0 {
                    let mut out_mut = out;
                    ffi::av_frame_free(&mut out_mut);
                    *error = "convert: av_frame_get_buffer failed".to_string();
                    return false;
                }
                out
            };
            (*out).color_range = (*src_frame).color_range;
            let mut scaled = ffi::sws_scale_frame(self.sws, out, src_frame);
            if scaled < 0 {
                scaled = ffi::sws_scale(
                    self.sws,
                    (*src_frame).data.as_ptr() as *const *const u8,
                    (*src_frame).linesize.as_ptr(),
                    0,
                    height,
                    (*out).data.as_ptr(),
                    (*out).linesize.as_ptr(),
                );
            }
            if scaled <= 0 {
                *error = "convert: swscale failed".to_string();
                return false;
            }
            (*out).colorspace = ffi::AVCOL_SPC_RGB;
            (*out).color_range = ffi::AVCOL_RANGE_JPEG;
            if dst.frame_ptr() == out {
                if let Some(storage) = dst.storage.as_mut() {
                    storage.timestamp = src.timestamp();
                    storage.duration = src.duration();
                    storage.keyframe = src.keyframe();
                }
            } else {
                *dst = VideoFrame::adopt(out, src.timestamp(), src.duration(), src.keyframe());
            }
            true
        }
    }

    /// Converts `src` into tightly packed BGRA.
    ///
    /// Writes straight into `dst` with swscale: no intermediate frame is
    /// allocated, and the caller's buffer becomes the final texture data.
    /// `dst` must hold at least `width * height * 4` bytes.
    pub fn convert_to_bgra(
        &mut self,
        src: &VideoFrame,
        dst: &mut [u8],
        error: &mut String,
    ) -> bool {
        let Some((_, len)) = Self::packed_layout(src, 4, "convert_to_bgra", error) else {
            return false;
        };
        if dst.len() < len {
            *error = format!("convert_to_bgra: destination buffer is smaller than {len} bytes");
            return false;
        }
        self.convert_to_packed_ptr(
            src,
            dst.as_mut_ptr(),
            dst.len(),
            ffi::AV_PIX_FMT_BGRA,
            4,
            "convert_to_bgra",
            error,
        )
    }

    /// Converts `src` into a freshly allocated, tightly packed BGRA buffer.
    ///
    /// The buffer is allocated without zeroing it first: swscale writes every
    /// byte of a successful conversion, so an initial memset would only waste
    /// memory bandwidth.
    pub fn convert_to_bgra_vec(&mut self, src: &VideoFrame, error: &mut String) -> Option<Vec<u8>> {
        let (_, len) = Self::packed_layout(src, 4, "convert_to_bgra", error)?;
        let mut dst = Vec::<u8>::with_capacity(len);
        if !self.convert_to_packed_ptr(
            src,
            dst.as_mut_ptr(),
            len,
            ffi::AV_PIX_FMT_BGRA,
            4,
            "convert_to_bgra",
            error,
        ) {
            return None;
        }
        // SAFETY: `convert_to_packed_ptr` wrote all `len` bytes on success.
        unsafe { dst.set_len(len) };
        Some(dst)
    }

    /// Converts `src` into `dst` as tightly packed RGBA, reusing the vector's
    /// allocation. No intermediate AVFrame is created.
    pub fn convert_to_rgba_vec_into(
        &mut self,
        src: &VideoFrame,
        dst: &mut Vec<u8>,
        error: &mut String,
    ) -> bool {
        let Some((_, len)) = Self::packed_layout(src, 4, "convert_to_rgba", error) else {
            return false;
        };
        dst.clear();
        dst.reserve(len);
        if !self.convert_to_packed_ptr(
            src,
            dst.as_mut_ptr(),
            len,
            ffi::AV_PIX_FMT_RGBA,
            4,
            "convert_to_rgba",
            error,
        ) {
            return false;
        }
        // SAFETY: swscale wrote all `len` bytes on success.
        unsafe { dst.set_len(len) };
        true
    }

    fn packed_layout(
        src: &VideoFrame,
        bytes_per_pixel: usize,
        label: &str,
        error: &mut String,
    ) -> Option<(usize, usize)> {
        if !src.valid() {
            *error = format!("{label}: source frame is empty");
            return None;
        }
        let width = src.width();
        let height = src.height();
        if width <= 0 || height <= 0 {
            *error = format!("{label}: source frame has no dimensions");
            return None;
        }
        let Some(stride) = (width as usize).checked_mul(bytes_per_pixel) else {
            *error = format!("{label}: frame is too large");
            return None;
        };
        let Some(len) = stride.checked_mul(height as usize) else {
            *error = format!("{label}: frame is too large");
            return None;
        };
        if stride > i32::MAX as usize {
            *error = format!("{label}: frame is too large");
            return None;
        }
        Some((stride, len))
    }

    fn convert_to_packed_ptr(
        &mut self,
        src: &VideoFrame,
        dst: *mut u8,
        dst_len: usize,
        dst_av: ffi::AVPixelFormat,
        bytes_per_pixel: usize,
        label: &str,
        error: &mut String,
    ) -> bool {
        let Some((stride, len)) = Self::packed_layout(src, bytes_per_pixel, label, error) else {
            return false;
        };
        if dst.is_null() || dst_len < len {
            *error = format!("{label}: destination buffer is smaller than {len} bytes");
            return false;
        }
        if !self.ensure_context(src, dst_av, error) {
            return false;
        }

        unsafe {
            let src_frame = src.frame_ptr();
            self.configure_colorspace(src_frame);
            let out_data = [dst, ptr::null_mut(), ptr::null_mut(), ptr::null_mut()];
            let out_linesize = [stride as i32, 0, 0, 0];
            let scaled = ffi::sws_scale(
                self.sws,
                (*src_frame).data.as_ptr() as *const *const u8,
                (*src_frame).linesize.as_ptr(),
                0,
                (*src_frame).height,
                out_data.as_ptr(),
                out_linesize.as_ptr(),
            );
            if scaled <= 0 {
                *error = format!("{label}: swscale failed");
                return false;
            }
        }
        true
    }

    fn ensure_context(
        &mut self,
        src: &VideoFrame,
        dst_av: ffi::AVPixelFormat,
        error: &mut String,
    ) -> bool {
        unsafe {
            let src_frame = src.frame_ptr();
            let width = (*src_frame).width;
            let height = (*src_frame).height;
            if self.sws.is_null()
                || self.src_width != width
                || self.src_height != height
                || self.src_format != (*src_frame).format
                || self.dst_av != dst_av
            {
                self.sws = ffi::sws_getCachedContext(
                    self.sws,
                    width,
                    height,
                    (*src_frame).format as ffi::AVPixelFormat,
                    width,
                    height,
                    dst_av,
                    ffi::SWS_BILINEAR as ffi::c_int,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null(),
                );
                if self.sws.is_null() {
                    *error = "convert: sws_getCachedContext failed".to_string();
                    return false;
                }
                self.src_width = width;
                self.src_height = height;
                self.src_format = (*src_frame).format;
                self.dst_av = dst_av;
                self.colorspace = None;
            }
            true
        }
    }

    fn configure_colorspace(&mut self, src_frame: *mut ffi::AVFrame) {
        unsafe {
            let colorspace = (*src_frame).colorspace;
            let color_range = (*src_frame).color_range;
            if self.colorspace == Some((colorspace, color_range)) {
                return;
            }
            let source_table = ffi::sws_getCoefficients(sws_matrix_for(colorspace));
            let destination_table = ffi::sws_getCoefficients(ffi::SWS_CS_DEFAULT as ffi::c_int);
            let source_range = if color_range == ffi::AVCOL_RANGE_JPEG {
                1
            } else {
                0
            };
            let destination_range = 1;
            ffi::sws_setColorspaceDetails(
                self.sws,
                source_table,
                source_range,
                destination_table,
                destination_range,
                0,
                1 << 16,
                1 << 16,
            );
            self.colorspace = Some((colorspace, color_range));
        }
    }
}

impl Drop for VideoFrameConverter {
    fn drop(&mut self) {
        if !self.sws.is_null() {
            unsafe { ffi::sws_freeContext(self.sws) };
            self.sws = ptr::null_mut();
        }
    }
}

#[allow(dead_code)]
fn _unused_cstr() -> &'static CStr {
    c""
}
