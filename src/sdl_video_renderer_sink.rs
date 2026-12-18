//! SDL2 VideoRendererSink. YUV420 frames go straight into an IYUV/NV12 texture;
//! anything else is converted on the CPU first.

use std::ffi::CString;
use std::os::raw::{c_int, c_void};
use std::ptr;

use crate::ffi;
use crate::perf::{
    CollectingSinkPerfRecorder, NoopSinkPerfRecorder, SinkPerfRecorder, SinkPerfStats,
};
use crate::video_frame::{PixelFormat, VideoFrame, VideoFrameConverter};
use crate::video_renderer_sink::VideoRendererSink;

#[derive(Clone, Debug)]
pub struct Options {
    pub title: String,
    pub window_width: i32,
    pub window_height: i32,
    pub vsync: bool,
    pub hidden: bool,
    pub resizable: bool,
    pub high_dpi: bool,
    /// SDL's YUV textures always use a BT.601 matrix. Enabling this converts
    /// on the CPU through swscale and uploads RGBA.
    pub accurate_color: bool,
    /// Collect per-stage conversion/upload/present/readback timings. Disabled
    /// by default so rendering reads no clocks for metrics.
    pub collect_perf: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            title: "vcm".to_string(),
            window_width: 1280,
            window_height: 720,
            vsync: true,
            hidden: false,
            resizable: true,
            high_dpi: true,
            accurate_color: false,
            collect_perf: false,
        }
    }
}

pub struct SdlVideoRendererSink {
    window: *mut ffi::SDL_Window,
    renderer: *mut ffi::SDL_Renderer,
    texture: *mut ffi::SDL_Texture,
    texture_format: ffi::SDL_PixelFormatEnum,
    coded_width: i32,
    coded_height: i32,
    quit: bool,
    owns_sdl_video: bool,
    accurate_color: bool,
    converter: VideoFrameConverter,
    converted_rgb: Vec<u8>,
    converted_frame: VideoFrame,

    capture_enabled: bool,
    has_capture: bool,
    captured_rgb: Vec<u8>,
    captured_width: i32,
    captured_height: i32,
    overlay_text: String,
    overlay_dirty: bool,
    overlay_texture: *mut ffi::SDL_Texture,
    overlay_width: i32,
    overlay_height: i32,
    perf: Box<dyn SinkPerfRecorder>,
}

impl SdlVideoRendererSink {
    pub fn create(options: &Options, error: &mut String) -> Option<Box<SdlVideoRendererSink>> {
        let mut sink = Box::new(SdlVideoRendererSink {
            window: ptr::null_mut(),
            renderer: ptr::null_mut(),
            texture: ptr::null_mut(),
            texture_format: ffi::SDL_PIXELFORMAT_UNKNOWN,
            coded_width: 0,
            coded_height: 0,
            quit: false,
            owns_sdl_video: false,
            accurate_color: options.accurate_color,
            converter: VideoFrameConverter::new(),
            converted_rgb: Vec::new(),
            converted_frame: VideoFrame::new(),
            capture_enabled: false,
            has_capture: false,
            captured_rgb: Vec::new(),
            captured_width: 0,
            captured_height: 0,
            overlay_text: String::new(),
            overlay_dirty: false,
            overlay_texture: ptr::null_mut(),
            overlay_width: 0,
            overlay_height: 0,
            perf: if options.collect_perf {
                Box::new(CollectingSinkPerfRecorder::new())
            } else {
                Box::new(NoopSinkPerfRecorder::new())
            },
        });

        unsafe {
            if (ffi::SDL_WasInit(ffi::SDL_INIT_VIDEO) & ffi::SDL_INIT_VIDEO) == 0 {
                if ffi::SDL_InitSubSystem(ffi::SDL_INIT_VIDEO) != 0 {
                    *error = format!("SDL_InitSubSystem(VIDEO): {}", sdl_error());
                    return None;
                }
                sink.owns_sdl_video = true;
            }

            set_hint(ffi::SDL_HINT_RENDER_SCALE_QUALITY, "linear");
            set_hint(ffi::SDL_HINT_VIDEO_MINIMIZE_ON_FOCUS_LOSS, "0");

            let mut window_flags = if options.hidden {
                ffi::SDL_WINDOW_HIDDEN
            } else {
                ffi::SDL_WINDOW_SHOWN
            };
            if options.resizable {
                window_flags |= ffi::SDL_WINDOW_RESIZABLE;
            }
            if options.high_dpi {
                window_flags |= ffi::SDL_WINDOW_ALLOW_HIGHDPI;
            }

            let title = CString::new(options.title.as_str()).unwrap_or_default();
            sink.window = ffi::SDL_CreateWindow(
                title.as_ptr(),
                ffi::SDL_WINDOWPOS_CENTERED,
                ffi::SDL_WINDOWPOS_CENTERED,
                options.window_width,
                options.window_height,
                window_flags,
            );
            if sink.window.is_null() {
                *error = format!("SDL_CreateWindow: {}", sdl_error());
                return None;
            }

            let vsync_flag = if options.vsync {
                ffi::SDL_RENDERER_PRESENTVSYNC
            } else {
                0
            };
            sink.renderer = ffi::SDL_CreateRenderer(
                sink.window,
                -1,
                ffi::SDL_RENDERER_ACCELERATED | vsync_flag,
            );
            if sink.renderer.is_null() {
                sink.renderer = ffi::SDL_CreateRenderer(sink.window, -1, vsync_flag);
            }
            if sink.renderer.is_null() {
                *error = format!("SDL_CreateRenderer: {}", sdl_error());
                return None;
            }

            ffi::SDL_SetRenderDrawColor(sink.renderer, 0, 0, 0, 255);
        }
        Some(sink)
    }

    pub fn pump_events(&mut self) -> bool {
        unsafe {
            let mut event: ffi::SDL_Event = std::mem::zeroed();
            while ffi::SDL_PollEvent(&mut event) != 0 {
                match event.type_ {
                    ffi::SDL_QUIT => self.quit = true,
                    ffi::SDL_KEYDOWN => {
                        let key = event.key.keysym.sym;
                        if key == ffi::SDLK_ESCAPE as i32 || key == ffi::SDLK_q as i32 {
                            self.quit = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        !self.quit
    }

    pub fn quit_requested(&self) -> bool {
        self.quit
    }

    /// Next pressed key, or None when the event queue is empty/quit was seen.
    /// The caller checks `quit_requested()` afterwards.
    pub fn poll_key(&mut self) -> Option<i32> {
        unsafe {
            let mut event: ffi::SDL_Event = std::mem::zeroed();
            loop {
                if ffi::SDL_PollEvent(&mut event) == 0 {
                    return None;
                }
                match event.type_ {
                    ffi::SDL_QUIT => {
                        self.quit = true;
                        return None;
                    }
                    ffi::SDL_KEYDOWN => return Some(event.key.keysym.sym),
                    _ => {}
                }
            }
        }
    }

    pub fn set_fullscreen(&mut self, fullscreen: bool) {
        if self.window.is_null() {
            return;
        }
        let flags = if fullscreen {
            ffi::SDL_WINDOW_FULLSCREEN_DESKTOP
        } else {
            0
        };
        unsafe {
            if ffi::SDL_SetWindowFullscreen(self.window, flags) != 0 {
                eprintln!("[vcm] SDL_SetWindowFullscreen: {}", sdl_error());
            }
        }
    }

    /// Reads the current render target into tightly packed RGB24 (PPM-friendly).
    pub fn capture_rgb24(
        &mut self,
        rgb: &mut Vec<u8>,
        width: &mut i32,
        height: &mut i32,
        error: &mut String,
    ) -> bool {
        self.readback_rgb24(rgb, width, height, error)
    }

    /// Deferred capture: reads every Render() back before Present() can swap it.
    pub fn set_capture_enabled(&mut self, enabled: bool) {
        self.capture_enabled = enabled;
    }

    /// Draws `text` over the video as a translucent top-left stats panel.
    /// An empty string clears the overlay. The text is rendered with a
    /// built-in 5x7 bitmap font so no font library is required.
    pub fn set_overlay_text(&mut self, text: &str) {
        if self.overlay_text != text {
            self.overlay_text.clear();
            self.overlay_text.push_str(text);
            self.overlay_dirty = true;
        }
    }

    fn destroy_overlay_texture(&mut self) {
        if !self.overlay_texture.is_null() {
            unsafe { ffi::SDL_DestroyTexture(self.overlay_texture) };
            self.overlay_texture = ptr::null_mut();
        }
        self.overlay_width = 0;
        self.overlay_height = 0;
    }

    fn rebuild_overlay_texture(&mut self, output_height: i32) {
        self.destroy_overlay_texture();
        self.overlay_dirty = false;
        if self.overlay_text.is_empty() {
            return;
        }
        let scale = (output_height / 360).clamp(1, 4) as i32;
        let lines: Vec<&str> = self.overlay_text.lines().collect();
        let cols = lines.iter().map(|line| line.chars().count()).max().unwrap_or(0) as i32;
        if cols == 0 {
            return;
        }
        const GLYPH_W: i32 = 5;
        const GLYPH_H: i32 = 7;
        const ADVANCE: i32 = 6;
        const LINE_H: i32 = 9;
        let pad = 4 * scale;
        let width = cols * ADVANCE * scale - scale + pad * 2;
        let height = lines.len() as i32 * LINE_H * scale - (LINE_H - GLYPH_H) * scale + pad * 2;
        if width <= 0 || height <= 0 {
            return;
        }
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        // Translucent dark panel.
        for pixel in pixels.chunks_exact_mut(4) {
            pixel[0] = 0;
            pixel[1] = 0;
            pixel[2] = 0;
            pixel[3] = 190;
        }
        let (text_r, text_g, text_b) = (235u8, 240u8, 235u8);
        for (line_index, line) in lines.iter().enumerate() {
            let mut pen_x = pad;
            let pen_y = pad + line_index as i32 * LINE_H * scale;
            for ch in line.chars() {
                let rows = glyph(ch);
                for (row_index, bits) in rows.iter().enumerate() {
                    for col in 0..GLYPH_W {
                        if (bits >> (GLYPH_W - 1 - col)) & 1 == 0 {
                            continue;
                        }
                        for sy in 0..scale {
                            for sx in 0..scale {
                                let x = pen_x + col * scale + sx;
                                let y = pen_y + row_index as i32 * scale + sy;
                                if x < 0 || y < 0 || x >= width || y >= height {
                                    continue;
                                }
                                let idx = ((y * width + x) * 4) as usize;
                                pixels[idx] = text_b;
                                pixels[idx + 1] = text_g;
                                pixels[idx + 2] = text_r;
                                pixels[idx + 3] = 255;
                            }
                        }
                    }
                }
                pen_x += ADVANCE * scale;
            }
        }
        unsafe {
            let texture = ffi::SDL_CreateTexture(
                self.renderer,
                ffi::SDL_PIXELFORMAT_ARGB8888,
                ffi::SDL_TEXTUREACCESS_STREAMING as c_int,
                width,
                height,
            );
            if texture.is_null() {
                return;
            }
            ffi::SDL_SetTextureBlendMode(texture, ffi::SDL_BLENDMODE_BLEND);
            let updated = ffi::SDL_UpdateTexture(
                texture,
                ptr::null(),
                pixels.as_ptr() as *const c_void,
                width * 4,
            );
            if updated != 0 {
                ffi::SDL_DestroyTexture(texture);
                return;
            }
            self.overlay_texture = texture;
            self.overlay_width = width;
            self.overlay_height = height;
        }
    }

    fn draw_overlay(&mut self, output_width: i32, output_height: i32) {
        if self.overlay_text.is_empty() {
            if self.overlay_dirty {
                self.destroy_overlay_texture();
                self.overlay_dirty = false;
            }
            return;
        }
        if self.overlay_dirty || self.overlay_texture.is_null() {
            self.rebuild_overlay_texture(output_height);
        }
        if self.overlay_texture.is_null() {
            return;
        }
        let scale = (output_height / 360).clamp(1, 4);
        let margin = 8 * scale;
        let max_width = (output_width - margin * 2).max(1);
        let max_height = (output_height - margin * 2).max(1);
        let w = self.overlay_width.min(max_width);
        let h = self.overlay_height.min(max_height);
        let dst = ffi::SDL_Rect {
            x: margin,
            y: margin,
            w,
            h,
        };
        let src = ffi::SDL_Rect {
            x: 0,
            y: 0,
            w,
            h,
        };
        unsafe {
            ffi::SDL_RenderCopy(self.renderer, self.overlay_texture, &src, &dst);
        }
    }

    pub fn take_captured_rgb24(
        &mut self,
        rgb: &mut Vec<u8>,
        width: &mut i32,
        height: &mut i32,
        error: &mut String,
    ) -> bool {
        if !self.has_capture {
            *error =
                "renderer: no captured frame; call set_capture_enabled(true) first".to_string();
            return false;
        }
        *rgb = std::mem::take(&mut self.captured_rgb);
        *width = self.captured_width;
        *height = self.captured_height;
        self.has_capture = false;
        true
    }

    fn ensure_texture(&mut self, format: PixelFormat, error: &mut String) -> bool {
        let width = self.coded_width;
        let height = self.coded_height;
        if width <= 0 || height <= 0 {
            *error = "renderer: initialize() was never called".to_string();
            return false;
        }
        let sdl_format = match format {
            PixelFormat::I420 => ffi::SDL_PIXELFORMAT_IYUV,
            PixelFormat::NV12 => ffi::SDL_PIXELFORMAT_NV12,
            PixelFormat::RGBA => ffi::SDL_PIXELFORMAT_ABGR8888,
            PixelFormat::Unknown => {
                *error = "renderer: unsupported pixel format".to_string();
                return false;
            }
        };
        if !self.texture.is_null() && self.texture_format == sdl_format {
            return true;
        }
        self.destroy_texture();
        unsafe {
            self.texture = ffi::SDL_CreateTexture(
                self.renderer,
                sdl_format,
                ffi::SDL_TEXTUREACCESS_STREAMING as c_int,
                width,
                height,
            );
        }
        if self.texture.is_null() {
            *error = format!("SDL_CreateTexture: {}", sdl_error());
            return false;
        }
        self.texture_format = sdl_format;
        true
    }

    fn upload_i420(&mut self, frame: &VideoFrame, error: &mut String) -> bool {
        self.upload_i420_raw(
            frame.plane_data(0),
            frame.plane_stride(0),
            frame.plane_data(1),
            frame.plane_stride(1),
            frame.plane_data(2),
            frame.plane_stride(2),
            error,
        )
    }

    fn upload_i420_raw(
        &mut self,
        y: *const u8,
        y_stride: i32,
        u: *const u8,
        u_stride: i32,
        v: *const u8,
        v_stride: i32,
        error: &mut String,
    ) -> bool {
        if !self.ensure_texture(PixelFormat::I420, error) {
            return false;
        }
        let ret = unsafe {
            ffi::SDL_UpdateYUVTexture(self.texture, ptr::null(), y, y_stride, u, u_stride, v, v_stride)
        };
        if ret != 0 {
            *error = format!("SDL_UpdateYUVTexture: {}", sdl_error());
            return false;
        }
        true
    }

    fn upload_nv12(&mut self, frame: &VideoFrame, error: &mut String) -> bool {
        if !self.ensure_texture(PixelFormat::NV12, error) {
            return false;
        }
        let ret = unsafe {
            ffi::SDL_UpdateNVTexture(
                self.texture,
                ptr::null(),
                frame.plane_data(0),
                frame.plane_stride(0),
                frame.plane_data(1),
                frame.plane_stride(1),
            )
        };
        if ret != 0 {
            *error = format!("SDL_UpdateNVTexture: {}", sdl_error());
            return false;
        }
        true
    }

    fn upload_rgba(&mut self, frame: &VideoFrame, error: &mut String) -> bool {
        let data = frame.plane_data(0) as *const c_void;
        let stride = frame.plane_stride(0);
        self.upload_rgba_raw(data, stride, error)
    }

    fn upload_rgba_raw(&mut self, data: *const c_void, stride: i32, error: &mut String) -> bool {
        if !self.ensure_texture(PixelFormat::RGBA, error) {
            return false;
        }
        let ret = unsafe {
            ffi::SDL_UpdateTexture(self.texture, ptr::null(), data, stride)
        };
        if ret != 0 {
            *error = format!("SDL_UpdateTexture: {}", sdl_error());
            return false;
        }
        true
    }

    fn draw_quad(&mut self) {
        unsafe {
            let mut output_width = 0;
            let mut output_height = 0;
            if ffi::SDL_GetRendererOutputSize(self.renderer, &mut output_width, &mut output_height)
                != 0
            {
                return;
            }
            let destination = fit_preserving_aspect(
                self.coded_width,
                self.coded_height,
                output_width,
                output_height,
            );
            ffi::SDL_RenderClear(self.renderer);
            ffi::SDL_RenderCopy(self.renderer, self.texture, ptr::null(), &destination);
            self.draw_overlay(output_width, output_height);

            if self.capture_enabled {
                let readback_timer = self.perf.start_timer();
                let mut ignored = String::new();
                let mut rgb = Vec::new();
                let mut width = 0;
                let mut height = 0;
                let ok = self.readback_rgb24(&mut rgb, &mut width, &mut height, &mut ignored);
                if ok {
                    self.captured_rgb = rgb;
                    self.captured_width = width;
                    self.captured_height = height;
                }
                self.has_capture = ok;
                self.perf.record_readback(&readback_timer);
            }
        }
    }

    fn destroy_texture(&mut self) {
        if !self.texture.is_null() {
            unsafe { ffi::SDL_DestroyTexture(self.texture) };
            self.texture = ptr::null_mut();
        }
        self.texture_format = ffi::SDL_PIXELFORMAT_UNKNOWN;
    }

    fn readback_rgb24(
        &mut self,
        rgb: &mut Vec<u8>,
        width: &mut i32,
        height: &mut i32,
        error: &mut String,
    ) -> bool {
        unsafe {
            let mut output_width = 0;
            let mut output_height = 0;
            if ffi::SDL_GetRendererOutputSize(self.renderer, &mut output_width, &mut output_height)
                != 0
            {
                *error = format!("SDL_GetRendererOutputSize: {}", sdl_error());
                return false;
            }
            let mut bgra = vec![0u8; output_width as usize * output_height as usize * 4];
            if ffi::SDL_RenderReadPixels(
                self.renderer,
                ptr::null(),
                ffi::SDL_PIXELFORMAT_ARGB8888,
                bgra.as_mut_ptr() as *mut c_void,
                output_width * 4,
            ) != 0
            {
                *error = format!("SDL_RenderReadPixels: {}", sdl_error());
                return false;
            }
            rgb.resize(output_width as usize * output_height as usize * 3, 0);
            for y in 0..output_height as usize {
                let source = &bgra[y * output_width as usize * 4..];
                let destination = &mut rgb[y * output_width as usize * 3..];
                for x in 0..output_width as usize {
                    destination[x * 3] = source[x * 4 + 2];
                    destination[x * 3 + 1] = source[x * 4 + 1];
                    destination[x * 3 + 2] = source[x * 4];
                }
            }
            *width = output_width;
            *height = output_height;
            true
        }
    }

    pub fn window(&self) -> *mut ffi::SDL_Window {
        self.window
    }

    pub fn renderer(&self) -> *mut ffi::SDL_Renderer {
        self.renderer
    }

    pub fn coded_width(&self) -> i32 {
        self.coded_width
    }

    pub fn coded_height(&self) -> i32 {
        self.coded_height
    }
}

impl VideoRendererSink for SdlVideoRendererSink {
    fn initialize(&mut self, coded_width: i32, coded_height: i32, error: &mut String) -> bool {
        if coded_width <= 0 || coded_height <= 0 {
            *error = "renderer: invalid stream dimensions".to_string();
            return false;
        }
        if coded_width != self.coded_width || coded_height != self.coded_height {
            self.coded_width = coded_width;
            self.coded_height = coded_height;
            self.destroy_texture();
            unsafe {
                if !self.window.is_null() {
                    ffi::SDL_SetWindowSize(self.window, coded_width, coded_height);
                    ffi::SDL_SetWindowPosition(
                        self.window,
                        ffi::SDL_WINDOWPOS_CENTERED,
                        ffi::SDL_WINDOWPOS_CENTERED,
                    );
                }
            }
        }
        true
    }

    fn render(&mut self, frame: &VideoFrame, error: &mut String) -> bool {
        if !frame.valid() {
            *error = "renderer: empty frame".to_string();
            return false;
        }
        if (frame.width() != self.coded_width || frame.height() != self.coded_height)
            && !self.initialize(frame.width(), frame.height(), error)
        {
            return false;
        }

        let planar_8bit = frame.bit_depth() == 8
            && (frame.format() == PixelFormat::I420 || frame.format() == PixelFormat::NV12);
        let mut uploaded = false;
        if frame.format() == PixelFormat::RGBA {
            let upload_timer = self.perf.start_timer();
            uploaded = self.upload_rgba(frame, error);
            self.perf.record_upload(&upload_timer);
        } else if planar_8bit && !self.accurate_color {
            if frame.format() == PixelFormat::I420 {
                let upload_timer = self.perf.start_timer();
                uploaded = self.upload_i420(frame, error);
                self.perf.record_upload(&upload_timer);
                if uploaded {
                    self.perf.record_direct_yuv();
                }
            } else {
                let mut nv12_error = String::new();
                let upload_timer = self.perf.start_timer();
                uploaded = self.upload_nv12(frame, &mut nv12_error);
                if uploaded {
                    self.perf.record_upload(&upload_timer);
                    self.perf.record_direct_yuv();
                } else {
                    let convert_timer = self.perf.start_timer();
                    let convert_ok = self.converter.convert(
                        frame,
                        PixelFormat::I420,
                        &mut self.converted_frame,
                        error,
                    );
                    self.perf.record_convert(&convert_timer);
                    if convert_ok {
                        let y = self.converted_frame.plane_data(0);
                        let y_stride = self.converted_frame.plane_stride(0);
                        let u = self.converted_frame.plane_data(1);
                        let u_stride = self.converted_frame.plane_stride(1);
                        let v = self.converted_frame.plane_data(2);
                        let v_stride = self.converted_frame.plane_stride(2);
                        let upload_timer = self.perf.start_timer();
                        uploaded =
                            self.upload_i420_raw(y, y_stride, u, u_stride, v, v_stride, error);
                        self.perf.record_upload(&upload_timer);
                        if uploaded {
                            self.perf.record_converted();
                        }
                    } else {
                        *error = format!("{nv12_error}; {error}");
                    }
                }
            }
        } else {
            // Convert straight into a reusable packed buffer and upload that,
            // avoiding an AVFrame + pixel buffer allocation per frame.
            let convert_timer = self.perf.start_timer();
            let convert_ok = self.converter.convert_to_rgba_vec_into(
                frame,
                &mut self.converted_rgb,
                error,
            );
            self.perf.record_convert(&convert_timer);
            if convert_ok {
                let data = self.converted_rgb.as_ptr() as *const c_void;
                let stride = self.coded_width * 4;
                let upload_timer = self.perf.start_timer();
                uploaded = self.upload_rgba_raw(data, stride, error);
                self.perf.record_upload(&upload_timer);
                if uploaded {
                    self.perf.record_converted();
                }
            }
        }

        if !uploaded {
            return false;
        }
        let present_timer = self.perf.start_timer();
        self.draw_quad();
        unsafe { ffi::SDL_RenderPresent(self.renderer) };
        self.perf.record_present(&present_timer);
        true
    }

    fn perf_stats(&self) -> Option<SinkPerfStats> {
        self.perf.snapshot()
    }

    fn reset_perf_stats(&mut self) {
        self.perf.reset();
    }
}

impl Drop for SdlVideoRendererSink {
    fn drop(&mut self) {
        self.destroy_overlay_texture();
        self.destroy_texture();
        unsafe {
            if !self.renderer.is_null() {
                ffi::SDL_DestroyRenderer(self.renderer);
            }
            if !self.window.is_null() {
                ffi::SDL_DestroyWindow(self.window);
            }
            if self.owns_sdl_video {
                ffi::SDL_QuitSubSystem(ffi::SDL_INIT_VIDEO);
            }
        }
    }
}

/// 5x7 bitmap font glyph rows (5 bits per row, most significant bit left).
/// Lowercase letters are folded to uppercase; unknown characters render '?'.
fn glyph(c: char) -> [u8; 7] {
    let c = c.to_ascii_uppercase();
    match c {
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b10101, 0b01010],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
        ':' => [0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b00000],
        '/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        '|' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        '+' => [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000],
        '%' => [0b11001, 0b11010, 0b00010, 0b00100, 0b01000, 0b01011, 0b10011],
        '(' => [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
        ')' => [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
        ',' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00100, 0b00100, 0b01000],
        '=' => [0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000],
        ' ' => [0b00000; 7],
        _ => [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b00000, 0b00100],
    }
}

fn set_hint(name: &[u8], value: &str) {
    let value = CString::new(value).unwrap_or_default();
    unsafe { ffi::SDL_SetHint(name.as_ptr() as *const std::os::raw::c_char, value.as_ptr()) };
}

fn sdl_error() -> String {
    unsafe {
        let error = ffi::SDL_GetError();
        if error.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(error)
                .to_string_lossy()
                .into_owned()
        }
    }
}

fn fit_preserving_aspect(
    src_width: i32,
    src_height: i32,
    dst_width: i32,
    dst_height: i32,
) -> ffi::SDL_Rect {
    let mut rect = ffi::SDL_Rect {
        x: 0,
        y: 0,
        w: dst_width,
        h: dst_height,
    };
    if src_width <= 0 || src_height <= 0 || dst_width <= 0 || dst_height <= 0 {
        return rect;
    }
    let src_aspect = src_width as f64 / src_height as f64;
    let dst_aspect = dst_width as f64 / dst_height as f64;
    if src_aspect > dst_aspect {
        rect.w = dst_width;
        rect.h = (dst_width as f64 / src_aspect).round() as i32;
    } else {
        rect.h = dst_height;
        rect.w = (dst_height as f64 * src_aspect).round() as i32;
    }
    rect.x = (dst_width - rect.w) / 2;
    rect.y = (dst_height - rect.h) / 2;
    rect
}
