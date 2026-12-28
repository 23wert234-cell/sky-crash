//! Zero-dependency pure-Rust Wayland wire protocol & `zwlr_layer_shell_v1` client.
//!
//! Speaks directly over `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY` (no `libwayland-client`,
//! no GTK/Qt/WebKit/browser window) so Sky Crash floats natively on Hyprland (0.40–0.57+/HyDE)
//! and KDE Plasma 6 Wayland as a borderless, per-pixel transparent `LAYER_OVERLAY` HUD.

use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;
use std::ffi::CString;
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::ptr;

pub const WL_DISPLAY_ID: u32 = 1;

// `zwlr_layer_shell_v1::layer`
pub const LAYER_TOP: u32 = 2;
pub const LAYER_OVERLAY: u32 = 3;

// `zwlr_layer_surface_v1::anchor`
pub const ANCHOR_TOP: u32 = 1;

// `zwlr_layer_surface_v1::keyboard_interactivity`
pub const KB_INTERACTIVITY_NONE: u32 = 0;
pub const KB_INTERACTIVITY_EXCLUSIVE: u32 = 1;
pub const KB_INTERACTIVITY_ON_DEMAND: u32 = 2;

// `wl_shm::format`
pub const WL_SHM_FORMAT_ARGB8888: u32 = 0;

// Linux evdev button codes
pub const BTN_LEFT: u32 = 272;
pub const BTN_RIGHT: u32 = 273;
pub const BTN_MIDDLE: u32 = 274;

#[derive(Debug, Clone)]
pub enum WaylandEvent {
    Configure { serial: u32, width: u32, height: u32 },
    Closed,
    PointerEnter { x: f64, y: f64 },
    PointerLeave,
    PointerMotion { x: f64, y: f64 },
    PointerButton { button: u32, pressed: bool },
    KeyboardEnter,
    KeyboardLeave,
    Key { keycode: u32, pressed: bool },
    Modifiers { shift: bool, caps: bool, ctrl: bool, alt: bool },
    RepeatInfo { rate: i32, delay: i32 },
    BufferRelease { buffer_id: u32 },
}

/// Low-level Wayland wire message encoder (native-endian, 4-byte aligned).
pub struct MsgBuilder {
    buf: Vec<u8>,
}

impl MsgBuilder {
    pub fn new(object_id: u32, opcode: u16) -> Self {
        let mut buf = Vec::with_capacity(32);
        buf.extend_from_slice(&object_id.to_ne_bytes());
        buf.extend_from_slice(&(opcode as u32).to_ne_bytes()); // length patched in finish()
        Self { buf }
    }

    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_ne_bytes());
        self
    }

    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_ne_bytes());
        self
    }

    pub fn string(&mut self, s: &str) -> &mut Self {
        let bytes = s.as_bytes();
        let len_with_nul = (bytes.len() + 1) as u32;
        self.u32(len_with_nul);
        self.buf.extend_from_slice(bytes);
        self.buf.push(0);
        while !self.buf.len().is_multiple_of(4) {
            self.buf.push(0);
        }
        self
    }

    pub fn finish(mut self) -> Vec<u8> {
        let len = self.buf.len() as u32;
        let opcode = u32::from_ne_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]) & 0xFFFF;
        let header_word1 = (len << 16) | opcode;
        self.buf[4..8].copy_from_slice(&header_word1.to_ne_bytes());
        self.buf
    }
}

/// Helper cursor for reading Wayland wire payloads.
pub struct MsgReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> MsgReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn u32(&mut self) -> Option<u32> {
        if self.pos + 4 > self.data.len() {
            return None;
        }
        let v = u32::from_ne_bytes([
            self.data[self.pos],
            self.data[self.pos + 1],
            self.data[self.pos + 2],
            self.data[self.pos + 3],
        ]);
        self.pos += 4;
        Some(v)
    }

    pub fn i32(&mut self) -> Option<i32> {
        self.u32().map(|v| v as i32)
    }

    pub fn fixed(&mut self) -> Option<f64> {
        self.i32().map(|v| v as f64 / 256.0)
    }

    pub fn string(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        let padded = (len + 3) & !3;
        if self.pos + padded > self.data.len() {
            return None;
        }
        let slice = if len > 0 {
            &self.data[self.pos..self.pos + len - 1]
        } else {
            &[]
        };
        self.pos += padded;
        Some(String::from_utf8_lossy(slice).into_owned())
    }
}

/// Shared memory ARGB8888 pixel buffer backed by `memfd_create` + `mmap`.
pub struct ShmBuffer {
    fd: RawFd,
    ptr: *mut u8,
    byte_len: usize,
    pub width: u32,
    pub height: u32,
    pub pool_id: u32,
    pub buffer_id: u32,
    pub busy: bool,
}

// SAFETY: `ShmBuffer` owns its private `memfd` mapping and is only touched by the single HUD thread.
unsafe impl Send for ShmBuffer {}

impl ShmBuffer {
    pub fn pixels_mut(&mut self) -> &mut [u32] {
        // SAFETY: `ptr` is page-aligned from `mmap`, `byte_len == width * height * 4`.
        unsafe {
            std::slice::from_raw_parts_mut(self.ptr as *mut u32, (self.width * self.height) as usize)
        }
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        unsafe {
            if !self.ptr.is_null() {
                libc::munmap(self.ptr as *mut libc::c_void, self.byte_len);
                self.ptr = ptr::null_mut();
            }
            if self.fd >= 0 {
                libc::close(self.fd);
                self.fd = -1;
            }
        }
    }
}

fn create_memfd(size: usize) -> Result<RawFd> {
    let name = CString::new("sky-crash-hud").unwrap();
    let fd = unsafe {
        libc::syscall(
            libc::SYS_memfd_create,
            name.as_ptr(),
            libc::MFD_CLOEXEC as libc::c_uint,
        ) as RawFd
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("memfd_create failed");
    }
    let rc = unsafe { libc::ftruncate(fd, size as libc::off_t) };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(err).context("ftruncate on memfd failed");
    }
    Ok(fd)
}

pub fn wayland_socket_path() -> Result<PathBuf> {
    let display = std::env::var("WAYLAND_DISPLAY")
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("WAYLAND_DISPLAY is not set"))?;
    let p = PathBuf::from(&display);
    if p.is_absolute() {
        return Ok(p);
    }
    let runtime = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("XDG_RUNTIME_DIR is not set"))?;
    Ok(PathBuf::from(runtime).join(display))
}

#[derive(Debug, Clone)]
struct GlobalInfo {
    name: u32,
    version: u32,
}

/// Active Wayland `zwlr_layer_shell_v1` client connection.
pub struct LayerShellClient {
    stream: UnixStream,
    recv_buf: Vec<u8>,
    next_id: u32,

    registry_id: u32,
    compositor_id: u32,
    compositor_version: u32,
    shm_id: u32,
    layer_shell_id: u32,
    layer_shell_version: u32,
    seat_id: u32,
    pointer_id: u32,
    keyboard_id: u32,
    surface_id: u32,
    layer_surface_id: u32,

    globals: HashMap<String, GlobalInfo>,
    buffers: [Option<ShmBuffer>; 2],
    pub configured: bool,
    pub width: u32,
    pub height: u32,
    pub buffer_scale: u32,
}

impl LayerShellClient {
    /// Connect to Wayland, discover globals, bind `zwlr_layer_shell_v1`, and create the top-center
    /// `LAYER_OVERLAY` surface. Returns `Err` cleanly if `zwlr_layer_shell_v1` is unsupported.
    pub fn connect_overlay(width: u32, height: u32, top_margin: i32) -> Result<Self> {
        let sock_path = wayland_socket_path()?;
        Self::connect_overlay_at_path(&sock_path, width, height, top_margin)
    }

    pub fn connect_overlay_at_path(
        sock_path: &std::path::Path,
        width: u32,
        height: u32,
        top_margin: i32,
    ) -> Result<Self> {
        let stream = UnixStream::connect(sock_path)
            .with_context(|| format!("Failed connecting to Wayland socket {}", sock_path.display()))?;
        stream
            .set_nonblocking(true)
            .context("Failed setting Wayland socket nonblocking")?;

        let mut client = Self {
            stream,
            recv_buf: Vec::with_capacity(8192),
            next_id: 2,
            registry_id: 0,
            compositor_id: 0,
            compositor_version: 0,
            shm_id: 0,
            layer_shell_id: 0,
            layer_shell_version: 0,
            seat_id: 0,
            pointer_id: 0,
            keyboard_id: 0,
            surface_id: 0,
            layer_surface_id: 0,
            globals: HashMap::new(),
            buffers: [None, None],
            configured: false,
            width,
            height,
            buffer_scale: 1,
        };

        // 1. wl_display.get_registry + initial sync roundtrip
        client.registry_id = client.alloc_id();
        let sync_cb = client.alloc_id();
        let mut m1 = MsgBuilder::new(WL_DISPLAY_ID, 1);
        m1.u32(client.registry_id);
        client.send_bytes(&m1.finish())?;

        let mut m2 = MsgBuilder::new(WL_DISPLAY_ID, 0);
        m2.u32(sync_cb);
        client.send_bytes(&m2.finish())?;

        client.wait_for_callback(sync_cb)?;

        // 2. Verify required globals
        let comp = client
            .globals
            .get("wl_compositor")
            .cloned()
            .ok_or_else(|| anyhow!("Wayland compositor missing wl_compositor"))?;
        let shm = client
            .globals
            .get("wl_shm")
            .cloned()
            .ok_or_else(|| anyhow!("Wayland compositor missing wl_shm"))?;
        let layer = client
            .globals
            .get("zwlr_layer_shell_v1")
            .cloned()
            .ok_or_else(|| anyhow!("Wayland compositor does not advertise zwlr_layer_shell_v1"))?;
        let seat = client.globals.get("wl_seat").cloned();

        // 3. Bind globals
        let cver = comp.version.min(4);
        client.compositor_version = cver;
        client.buffer_scale = if cver >= 3 { 2 } else { 1 };
        client.compositor_id = client.bind_global(comp.name, "wl_compositor", cver)?;
        client.shm_id = client.bind_global(shm.name, "wl_shm", shm.version.min(1))?;
        let lver = layer.version.min(4);
        client.layer_shell_version = lver;
        client.layer_shell_id = client.bind_global(layer.name, "zwlr_layer_shell_v1", lver)?;
        if let Some(s) = seat {
            client.seat_id = client.bind_global(s.name, "wl_seat", s.version.min(5))?;
        }

        // 4. Create wl_surface + zwlr_layer_surface_v1 (LAYER_OVERLAY, anchored TOP, exclusive_zone 0)
        client.surface_id = client.alloc_id();
        let mut cs = MsgBuilder::new(client.compositor_id, 0);
        cs.u32(client.surface_id);
        client.send_bytes(&cs.finish())?;

        if client.buffer_scale > 1 {
            // wl_surface.set_buffer_scale (opcode 8, since wl_compositor v3)
            let mut sc = MsgBuilder::new(client.surface_id, 8);
            sc.i32(client.buffer_scale as i32);
            client.send_bytes(&sc.finish())?;
        }

        client.layer_surface_id = client.alloc_id();
        let mut gls = MsgBuilder::new(client.layer_shell_id, 0);
        gls.u32(client.layer_surface_id)
            .u32(client.surface_id)
            .u32(0) // null output -> compositor places on active monitor
            .u32(LAYER_OVERLAY)
            .string("sky-crash-hud");
        client.send_bytes(&gls.finish())?;

        // set_size, set_anchor(TOP), set_exclusive_zone(0), set_margin(top,0,0,0), keyboard(ON_DEMAND)
        client.send_set_size(width, height)?;
        let mut anc = MsgBuilder::new(client.layer_surface_id, 1);
        anc.u32(ANCHOR_TOP);
        client.send_bytes(&anc.finish())?;

        let mut ez = MsgBuilder::new(client.layer_surface_id, 2);
        ez.i32(0);
        client.send_bytes(&ez.finish())?;

        let mut mg = MsgBuilder::new(client.layer_surface_id, 3);
        mg.i32(top_margin).i32(0).i32(0).i32(0);
        client.send_bytes(&mg.finish())?;

        let kb_mode = if lver >= 4 {
            KB_INTERACTIVITY_ON_DEMAND
        } else {
            KB_INTERACTIVITY_NONE
        };
        client.set_keyboard_interactivity(kb_mode)?;

        // Initial empty commit required by layer-shell before first configure
        client.commit_surface()?;

        Ok(client)
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn bind_global(&mut self, name: u32, interface: &str, version: u32) -> Result<u32> {
        let new_id = self.alloc_id();
        let mut m = MsgBuilder::new(self.registry_id, 0);
        m.u32(name).string(interface).u32(version).u32(new_id);
        self.send_bytes(&m.finish())?;
        Ok(new_id)
    }

    pub fn set_keyboard_interactivity(&mut self, mode: u32) -> Result<()> {
        let effective = if self.layer_shell_version < 4 && mode == KB_INTERACTIVITY_ON_DEMAND {
            KB_INTERACTIVITY_NONE
        } else {
            mode
        };
        let mut m = MsgBuilder::new(self.layer_surface_id, 4);
        m.u32(effective);
        self.send_bytes(&m.finish())
    }

    pub fn request_resize(&mut self, width: u32, height: u32) -> Result<()> {
        if self.width == width && self.height == height {
            return Ok(());
        }
        self.width = width;
        self.height = height;
        self.send_set_size(width, height)?;
        self.commit_surface()
    }

    fn send_set_size(&mut self, width: u32, height: u32) -> Result<()> {
        let mut sz = MsgBuilder::new(self.layer_surface_id, 0);
        sz.u32(width).u32(height);
        self.send_bytes(&sz.finish())
    }

    pub fn ack_configure(&mut self, serial: u32) -> Result<()> {
        let mut ack = MsgBuilder::new(self.layer_surface_id, 6);
        ack.u32(serial);
        self.send_bytes(&ack.finish())
    }

    pub fn commit_surface(&mut self) -> Result<()> {
        let m = MsgBuilder::new(self.surface_id, 6);
        self.send_bytes(&m.finish())
    }

    fn destroy_shm_buffer(&mut self, buf: ShmBuffer) {
        let _ = self.send_bytes(&MsgBuilder::new(buf.buffer_id, 0).finish());
        let _ = self.send_bytes(&MsgBuilder::new(buf.pool_id, 1).finish());
        drop(buf);
    }

    fn allocate_shm_buffer(&mut self, width: u32, height: u32) -> Result<ShmBuffer> {
        let stride = width * 4;
        let byte_len = (stride * height) as usize;
        let fd = create_memfd(byte_len)?;
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                byte_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            let err = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err).context("mmap on memfd failed");
        }

        let pool_id = self.alloc_id();
        let mut cp = MsgBuilder::new(self.shm_id, 0);
        cp.u32(pool_id).i32(byte_len as i32);
        if let Err(e) = self.send_bytes_with_fd(&cp.finish(), fd) {
            unsafe {
                libc::munmap(ptr, byte_len);
                libc::close(fd);
            }
            return Err(e);
        }

        let buffer_id = self.alloc_id();
        let mut cb = MsgBuilder::new(pool_id, 0);
        cb.u32(buffer_id)
            .i32(0)
            .i32(width as i32)
            .i32(height as i32)
            .i32(stride as i32)
            .u32(WL_SHM_FORMAT_ARGB8888);
        self.send_bytes(&cb.finish())?;

        Ok(ShmBuffer {
            fd,
            ptr: ptr as *mut u8,
            byte_len,
            width,
            height,
            pool_id,
            buffer_id,
            busy: false,
        })
    }

    /// Render pixels via `draw_fn(pixels, phys_w, phys_h, scale)` into a free ARGB8888 SHM slot and commit.
    pub fn render_and_commit<F>(&mut self, draw_fn: F) -> Result<()>
    where
        F: FnOnce(&mut [u32], u32, u32, u32),
    {
        if !self.configured || self.width == 0 || self.height == 0 {
            return Ok(());
        }
        let scale = self.buffer_scale.max(1);
        let lw = self.width;
        let lh = self.height;
        let pw = lw * scale;
        let ph = lh * scale;

        // Choose a free buffer slot (0 or 1), reallocating if dimensions changed
        let slot_idx = if self.buffers[0]
            .as_ref()
            .map(|b| !b.busy && b.width == pw && b.height == ph)
            .unwrap_or(false)
        {
            0
        } else if self.buffers[1]
            .as_ref()
            .map(|b| !b.busy && b.width == pw && b.height == ph)
            .unwrap_or(false)
        {
            1
        } else if self.buffers[0].as_ref().map(|b| !b.busy).unwrap_or(true) {
            if let Some(old) = self.buffers[0].take() {
                self.destroy_shm_buffer(old);
            }
            self.buffers[0] = Some(self.allocate_shm_buffer(pw, ph)?);
            0
        } else {
            if let Some(old) = self.buffers[1].take() {
                self.destroy_shm_buffer(old);
            }
            self.buffers[1] = Some(self.allocate_shm_buffer(pw, ph)?);
            1
        };

        let buf = self.buffers[slot_idx].as_mut().unwrap();
        draw_fn(buf.pixels_mut(), pw, ph, scale);
        buf.busy = true;
        let buf_id = buf.buffer_id;

        let mut att = MsgBuilder::new(self.surface_id, 1);
        att.u32(buf_id).i32(0).i32(0);
        self.send_bytes(&att.finish())?;

        // wl_surface.damage uses surface-local (logical) coordinates
        let mut dmg = MsgBuilder::new(self.surface_id, 2);
        dmg.i32(0).i32(0).i32(lw as i32).i32(lh as i32);
        self.send_bytes(&dmg.finish())?;

        self.commit_surface()
    }

    /// Wait up to `timeout_ms` for Wayland socket readability, then drain and decode all pending events.
    pub fn poll_events(&mut self, timeout_ms: i32) -> Result<Vec<WaylandEvent>> {
        let mut pfd = libc::pollfd {
            fd: self.stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(err).context("poll on Wayland socket failed");
            }
        }
        if (pfd.revents & (libc::POLLHUP | libc::POLLERR)) != 0 && (pfd.revents & libc::POLLIN) == 0 {
            bail!("Wayland compositor closed connection");
        }
        if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
            self.read_available()?;
        }
        self.decode_buffered_events(None)
    }

    fn wait_for_callback(&mut self, callback_id: u32) -> Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut done = false;
        while !done && std::time::Instant::now() < deadline {
            let mut pfd = libc::pollfd {
                fd: self.stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
            if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
                self.read_available()?;
                let _ = self.decode_buffered_events(Some((callback_id, &mut done)))?;
            }
        }
        if !done {
            bail!("Timed out waiting for Wayland wl_display.sync roundtrip");
        }
        Ok(())
    }

    fn read_available(&mut self) -> Result<()> {
        let fd = self.stream.as_raw_fd();
        let mut data_buf = [0u8; 4096];
        let mut cmsg_buf = [0usize; 32]; // 256 bytes, pointer-aligned for cmsghdr

        loop {
            let mut iov = libc::iovec {
                iov_base: data_buf.as_mut_ptr() as *mut libc::c_void,
                iov_len: data_buf.len(),
            };
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cmsg_buf.as_mut_ptr() as *mut libc::c_void;
            msg.msg_controllen = std::mem::size_of_val(&cmsg_buf);

            let n = unsafe { libc::recvmsg(fd, &mut msg, libc::MSG_DONTWAIT) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::Interrupted
                {
                    break;
                }
                return Err(err).context("recvmsg from Wayland socket failed");
            }
            if n == 0 {
                bail!("Wayland compositor EOF");
            }

            // Close any received ancillary fds (e.g. wl_keyboard.keymap fd) so we never leak fds
            unsafe {
                let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
                while !cmsg.is_null() {
                    if (*cmsg).cmsg_level == libc::SOL_SOCKET
                        && (*cmsg).cmsg_type == libc::SCM_RIGHTS
                    {
                        let data_ptr = libc::CMSG_DATA(cmsg);
                        let header_len = libc::CMSG_LEN(0) as usize;
                        let total_len = (*cmsg).cmsg_len as usize;
                        if total_len > header_len {
                            let num_fds = (total_len - header_len) / std::mem::size_of::<RawFd>();
                            let fds = std::slice::from_raw_parts(data_ptr as *const RawFd, num_fds);
                            for &rfd in fds {
                                if rfd >= 0 {
                                    libc::close(rfd);
                                }
                            }
                        }
                    }
                    cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
                }
            }

            self.recv_buf.extend_from_slice(&data_buf[..n as usize]);
        }
        Ok(())
    }

    fn decode_buffered_events(
        &mut self,
        mut sync_target: Option<(u32, &mut bool)>,
    ) -> Result<Vec<WaylandEvent>> {
        let mut events = Vec::new();
        let mut seat_bind_pointer = false;
        let mut seat_bind_keyboard = false;

        let mut offset = 0usize;
        while self.recv_buf.len().saturating_sub(offset) >= 8 {
            let obj_id = u32::from_ne_bytes([
                self.recv_buf[offset],
                self.recv_buf[offset + 1],
                self.recv_buf[offset + 2],
                self.recv_buf[offset + 3],
            ]);
            let word1 = u32::from_ne_bytes([
                self.recv_buf[offset + 4],
                self.recv_buf[offset + 5],
                self.recv_buf[offset + 6],
                self.recv_buf[offset + 7],
            ]);
            let msg_len = (word1 >> 16) as usize;
            let opcode = (word1 & 0xFFFF) as u16;
            if msg_len < 8 {
                bail!("Malformed Wayland message length {msg_len}");
            }
            if offset + msg_len > self.recv_buf.len() {
                break;
            }
            let payload = &self.recv_buf[offset + 8..offset + msg_len];
            offset += msg_len;

            let mut r = MsgReader::new(payload);

            if obj_id == WL_DISPLAY_ID {
                if opcode == 0 {
                    // wl_display.error
                    let err_obj = r.u32().unwrap_or(0);
                    let code = r.u32().unwrap_or(0);
                    let msg = r.string().unwrap_or_default();
                    bail!("Wayland protocol error on obj {err_obj} (code {code}): {msg}");
                }
            } else if let Some((cb_id, ref mut done_flag)) = sync_target {
                if obj_id == cb_id && opcode == 0 {
                    **done_flag = true;
                    continue;
                }
            }

            if obj_id == self.registry_id && opcode == 0 {
                // wl_registry.global(name, interface, version)
                if let (Some(name), Some(iface), Some(ver)) = (r.u32(), r.string(), r.u32()) {
                    self.globals.insert(iface, GlobalInfo { name, version: ver });
                }
            } else if self.seat_id != 0 && obj_id == self.seat_id && opcode == 0 {
                // wl_seat.capabilities(caps)
                if let Some(caps) = r.u32() {
                    if (caps & 1) != 0 && self.pointer_id == 0 {
                        seat_bind_pointer = true;
                    }
                    if (caps & 2) != 0 && self.keyboard_id == 0 {
                        seat_bind_keyboard = true;
                    }
                }
            } else if self.layer_surface_id != 0 && obj_id == self.layer_surface_id {
                match opcode {
                    0 => {
                        if let (Some(serial), Some(w), Some(h)) = (r.u32(), r.u32(), r.u32()) {
                            events.push(WaylandEvent::Configure {
                                serial,
                                width: w,
                                height: h,
                            });
                        }
                    }
                    1 => events.push(WaylandEvent::Closed),
                    _ => {}
                }
            } else if self.pointer_id != 0 && obj_id == self.pointer_id {
                match opcode {
                    0 => {
                        // enter(serial, surface, sx, sy)
                        let _ = r.u32();
                        let _ = r.u32();
                        if let (Some(x), Some(y)) = (r.fixed(), r.fixed()) {
                            events.push(WaylandEvent::PointerEnter { x, y });
                        }
                    }
                    1 => events.push(WaylandEvent::PointerLeave),
                    2 => {
                        // motion(time, sx, sy)
                        let _ = r.u32();
                        if let (Some(x), Some(y)) = (r.fixed(), r.fixed()) {
                            events.push(WaylandEvent::PointerMotion { x, y });
                        }
                    }
                    3 => {
                        // button(serial, time, button, state)
                        let _ = r.u32();
                        let _ = r.u32();
                        if let (Some(btn), Some(state)) = (r.u32(), r.u32()) {
                            events.push(WaylandEvent::PointerButton {
                                button: btn,
                                pressed: state == 1,
                            });
                        }
                    }
                    _ => {}
                }
            } else if self.keyboard_id != 0 && obj_id == self.keyboard_id {
                match opcode {
                    1 => events.push(WaylandEvent::KeyboardEnter),
                    2 => events.push(WaylandEvent::KeyboardLeave),
                    3 => {
                        // key(serial, time, key, state)
                        let _ = r.u32();
                        let _ = r.u32();
                        if let (Some(keycode), Some(state)) = (r.u32(), r.u32()) {
                            events.push(WaylandEvent::Key {
                                keycode,
                                pressed: state == 1,
                            });
                        }
                    }
                    4 => {
                        // modifiers(serial, depressed, latched, locked, group)
                        let _ = r.u32();
                        let depressed = r.u32().unwrap_or(0);
                        let latched = r.u32().unwrap_or(0);
                        let locked = r.u32().unwrap_or(0);
                        let active = depressed | latched;
                        events.push(WaylandEvent::Modifiers {
                            shift: (active & 0x01) != 0,
                            caps: (locked & 0x02) != 0,
                            ctrl: (active & 0x04) != 0,
                            alt: (active & 0x08) != 0,
                        });
                    }
                    5 => {
                        if let (Some(rate), Some(delay)) = (r.i32(), r.i32()) {
                            events.push(WaylandEvent::RepeatInfo { rate, delay });
                        }
                    }
                    _ => {}
                }
            } else if opcode == 0 {
                // Check wl_buffer.release
                for slot in &mut self.buffers {
                    if let Some(b) = slot.as_mut() {
                        if b.buffer_id == obj_id {
                            b.busy = false;
                            events.push(WaylandEvent::BufferRelease { buffer_id: obj_id });
                        }
                    }
                }
            }
        }

        if offset > 0 {
            self.recv_buf.drain(0..offset);
        }

        if seat_bind_pointer && self.seat_id != 0 && self.pointer_id == 0 {
            let pid = self.alloc_id();
            self.pointer_id = pid;
            let mut m = MsgBuilder::new(self.seat_id, 0);
            m.u32(pid);
            self.send_bytes(&m.finish())?;
        }
        if seat_bind_keyboard && self.seat_id != 0 && self.keyboard_id == 0 {
            let kid = self.alloc_id();
            self.keyboard_id = kid;
            let mut m = MsgBuilder::new(self.seat_id, 1);
            m.u32(kid);
            self.send_bytes(&m.finish())?;
        }

        Ok(events)
    }

    fn send_bytes(&self, bytes: &[u8]) -> Result<()> {
        let fd = self.stream.as_raw_fd();
        let mut written = 0usize;
        while written < bytes.len() {
            let n = unsafe {
                libc::send(
                    fd,
                    bytes[written..].as_ptr() as *const libc::c_void,
                    bytes.len() - written,
                    libc::MSG_NOSIGNAL,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::Interrupted
                {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    continue;
                }
                return Err(err).context("send to Wayland socket failed");
            }
            written += n as usize;
        }
        Ok(())
    }

    fn send_bytes_with_fd(&self, bytes: &[u8], pass_fd: RawFd) -> Result<()> {
        let fd = self.stream.as_raw_fd();
        let mut iov = libc::iovec {
            iov_base: bytes.as_ptr() as *mut libc::c_void,
            iov_len: bytes.len(),
        };
        let cmsg_space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize };
        let words = cmsg_space.div_ceil(std::mem::size_of::<usize>());
        let mut cmsg_buf = vec![0usize; words]; // guaranteed pointer-aligned for cmsghdr

        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = cmsg_space;

        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as usize;
            ptr::copy_nonoverlapping(
                &pass_fd as *const RawFd as *const u8,
                libc::CMSG_DATA(cmsg),
                std::mem::size_of::<RawFd>(),
            );
        }

        loop {
            let n = unsafe { libc::sendmsg(fd, &msg, libc::MSG_NOSIGNAL) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::Interrupted
                {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    continue;
                }
                return Err(err).context("sendmsg(SCM_RIGHTS) to Wayland socket failed");
            }
            return Ok(());
        }
    }
}

/// Translate Linux evdev keycode + Shift/CapsLock into a US QWERTY printable ASCII character.
pub fn evdev_to_char(keycode: u32, shift: bool, caps: bool) -> Option<char> {
    let upper = shift ^ caps;
    let letter = match keycode {
        16 => Some('q'),
        17 => Some('w'),
        18 => Some('e'),
        19 => Some('r'),
        20 => Some('t'),
        21 => Some('y'),
        22 => Some('u'),
        23 => Some('i'),
        24 => Some('o'),
        25 => Some('p'),
        30 => Some('a'),
        31 => Some('s'),
        32 => Some('d'),
        33 => Some('f'),
        34 => Some('g'),
        35 => Some('h'),
        36 => Some('j'),
        37 => Some('k'),
        38 => Some('l'),
        44 => Some('z'),
        45 => Some('x'),
        46 => Some('c'),
        47 => Some('v'),
        48 => Some('b'),
        49 => Some('n'),
        50 => Some('m'),
        _ => None,
    };
    if let Some(c) = letter {
        return Some(if upper { c.to_ascii_uppercase() } else { c });
    }
    let sym = match keycode {
        2 => ('1', '!'),
        3 => ('2', '@'),
        4 => ('3', '#'),
        5 => ('4', '$'),
        6 => ('5', '%'),
        7 => ('6', '^'),
        8 => ('7', '&'),
        9 => ('8', '*'),
        10 => ('9', '('),
        11 => ('0', ')'),
        12 => ('-', '_'),
        13 => ('=', '+'),
        26 => ('[', '{'),
        27 => (']', '}'),
        39 => (';', ':'),
        40 => ('\'', '"'),
        41 => ('`', '~'),
        43 => ('\\', '|'),
        51 => (',', '<'),
        52 => ('.', '>'),
        53 => ('/', '?'),
        57 => (' ', ' '),
        // Numpad keys
        55 => ('*', '*'),
        71 => ('7', '7'),
        72 => ('8', '8'),
        73 => ('9', '9'),
        74 => ('-', '-'),
        75 => ('4', '4'),
        76 => ('5', '5'),
        77 => ('6', '6'),
        78 => ('+', '+'),
        79 => ('1', '1'),
        80 => ('2', '2'),
        81 => ('3', '3'),
        82 => ('0', '0'),
        83 => ('.', '.'),
        98 => ('/', '/'),
        _ => return None,
    };
    Some(if shift { sym.1 } else { sym.0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_wayland_wire_messages() {
        let mut m = MsgBuilder::new(7, 3);
        m.u32(42).i32(-12).string("sky-crash-hud");
        let bytes = m.finish();

        // Header: 8 bytes + u32(4) + i32(4) + str_len(4) + "sky-crash-hud\0"(14) + pad(2) = 36
        assert_eq!(bytes.len(), 36);
        let obj = u32::from_ne_bytes(bytes[0..4].try_into().unwrap());
        let w1 = u32::from_ne_bytes(bytes[4..8].try_into().unwrap());
        assert_eq!(obj, 7);
        assert_eq!(w1 >> 16, 36);
        assert_eq!(w1 & 0xFFFF, 3);

        let mut r = MsgReader::new(&bytes[8..]);
        assert_eq!(r.u32(), Some(42));
        assert_eq!(r.i32(), Some(-12));
        assert_eq!(r.string().as_deref(), Some("sky-crash-hud"));
    }

    #[test]
    fn evdev_key_translation_respects_shift_and_caps() {
        assert_eq!(evdev_to_char(30, false, false), Some('a'));
        assert_eq!(evdev_to_char(30, true, false), Some('A'));
        assert_eq!(evdev_to_char(30, true, true), Some('a'));
        assert_eq!(evdev_to_char(3, false, false), Some('2'));
        assert_eq!(evdev_to_char(3, true, false), Some('@'));
        assert_eq!(evdev_to_char(57, false, false), Some(' '));
    }

    #[test]
    fn end_to_end_mock_wayland_layer_shell_handshake_and_shm_fd_passing() {
        use std::io::Write;
        use std::os::unix::net::UnixListener;

        let sock_path = std::env::temp_dir().join(format!(
            "skycrash_mock_wl_{}_{}.sock",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server_thread = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let fd = conn.as_raw_fd();
            let mut raw = Vec::new();
            let mut received_shm_fd: Option<RawFd> = None;

            let read_chunk = |fd: RawFd, buf: &mut Vec<u8>, shm_fd: &mut Option<RawFd>| {
                let mut data = [0u8; 4096];
                let mut cmsg = [0usize; 32];
                let mut iov = libc::iovec {
                    iov_base: data.as_mut_ptr() as *mut libc::c_void,
                    iov_len: data.len(),
                };
                let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
                msg.msg_iov = &mut iov;
                msg.msg_iovlen = 1;
                msg.msg_control = cmsg.as_mut_ptr() as *mut libc::c_void;
                msg.msg_controllen = std::mem::size_of_val(&cmsg);
                let n = unsafe { libc::recvmsg(fd, &mut msg, 0) };
                assert!(n > 0, "mock compositor expected Wayland bytes");
                buf.extend_from_slice(&data[..n as usize]);
                unsafe {
                    let c = libc::CMSG_FIRSTHDR(&msg);
                    if !c.is_null()
                        && (*c).cmsg_level == libc::SOL_SOCKET
                        && (*c).cmsg_type == libc::SCM_RIGHTS
                    {
                        let rfd = *(libc::CMSG_DATA(c) as *const RawFd);
                        *shm_fd = Some(rfd);
                    }
                }
            };

            // Step 1: Receive get_registry(2) + sync(3)
            while raw.len() < 24 {
                read_chunk(fd, &mut raw, &mut received_shm_fd);
            }
            // Advertise wl_compositor, wl_shm, zwlr_layer_shell_v1, wl_seat + callback.done(3)
            for (name, iface, ver) in [
                (1u32, "wl_compositor", 6u32),
                (2, "wl_shm", 1),
                (3, "zwlr_layer_shell_v1", 4),
                (4, "wl_seat", 7),
            ] {
                let mut g = MsgBuilder::new(2, 0);
                g.u32(name).string(iface).u32(ver);
                conn.write_all(&g.finish()).unwrap();
            }
            let mut done = MsgBuilder::new(3, 0);
            done.u32(0);
            conn.write_all(&done.finish()).unwrap();
            raw.clear();

            // Step 2: Wait for bind + create_surface + get_layer_surface + initial commit
            let mut layer_surface_id = 0u32;
            let mut saw_commit = false;
            while !saw_commit {
                read_chunk(fd, &mut raw, &mut received_shm_fd);
                let mut off = 0usize;
                while raw.len().saturating_sub(off) >= 8 {
                    let obj = u32::from_ne_bytes(raw[off..off + 4].try_into().unwrap());
                    let w1 = u32::from_ne_bytes(raw[off + 4..off + 8].try_into().unwrap());
                    let len = (w1 >> 16) as usize;
                    let op = (w1 & 0xFFFF) as u16;
                    if off + len > raw.len() {
                        break;
                    }
                    let payload = &raw[off + 8..off + len];
                    // zwlr_layer_shell_v1 is bound at obj 6 (4=comp, 5=shm, 6=layer_shell, 7=seat)
                    if obj == 6 && op == 0 {
                        let mut r = MsgReader::new(payload);
                        layer_surface_id = r.u32().unwrap();
                        let _surface = r.u32().unwrap();
                        let _output = r.u32().unwrap();
                        assert_eq!(r.u32(), Some(LAYER_OVERLAY));
                        assert_eq!(r.string().as_deref(), Some("sky-crash-hud"));
                    }
                    // wl_surface is obj 8, commit is opcode 6
                    if obj == 8 && op == 6 {
                        saw_commit = true;
                    }
                    off += len;
                }
                raw.drain(0..off);
            }
            assert!(layer_surface_id > 0);

            // Step 3: Send zwlr_layer_surface_v1.configure(serial=99, 580, 64)
            let mut cfg = MsgBuilder::new(layer_surface_id, 0);
            cfg.u32(99).u32(580).u32(64);
            conn.write_all(&cfg.finish()).unwrap();

            // Step 4: Wait until client sends SCM_RIGHTS memfd + attach + commit
            let mut saw_render_commit = false;
            while !saw_render_commit || received_shm_fd.is_none() {
                read_chunk(fd, &mut raw, &mut received_shm_fd);
                let mut off = 0usize;
                while raw.len().saturating_sub(off) >= 8 {
                    let obj = u32::from_ne_bytes(raw[off..off + 4].try_into().unwrap());
                    let w1 = u32::from_ne_bytes(raw[off + 4..off + 8].try_into().unwrap());
                    let len = (w1 >> 16) as usize;
                    let op = (w1 & 0xFFFF) as u16;
                    if off + len > raw.len() {
                        break;
                    }
                    if obj == 8 && op == 6 {
                        saw_render_commit = true;
                    }
                    off += len;
                }
                raw.drain(0..off);
            }

            // Step 5: Verify pixel written into shared memfd arrived across SCM_RIGHTS!
            let rfd = received_shm_fd.unwrap();
            let mut first_px = [0u8; 4];
            let n = unsafe {
                libc::pread(rfd, first_px.as_mut_ptr() as *mut libc::c_void, 4, 0)
            };
            unsafe { libc::close(rfd) };
            assert_eq!(n, 4);
            assert_eq!(u32::from_ne_bytes(first_px), 0xFF112233);
        });

        let mut client = LayerShellClient::connect_overlay_at_path(&sock_path, 580, 64, 12).unwrap();
        assert_eq!(client.buffer_scale, 2);

        let events = client.poll_events(1000).unwrap();
        let mut serial = 0;
        for ev in events {
            if let WaylandEvent::Configure { serial: s, width, height } = ev {
                assert_eq!((width, height), (580, 64));
                serial = s;
            }
        }
        assert_eq!(serial, 99);
        client.configured = true;
        client.ack_configure(serial).unwrap();
        client
            .render_and_commit(|pixels, pw, ph, scale| {
                assert_eq!((pw, ph, scale), (1160, 128, 2));
                pixels[0] = 0xFF112233;
            })
            .unwrap();

        server_thread.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }
}
