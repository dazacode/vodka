//! Phone media: a mod's own app on the in-game phone's screen.
//!
//! The title draws the phone's screen into a 512 x 1024 RGBA8 render target
//! and maps that onto the phone in the player's hand. A mod that wants to
//! show an app there names a helper program in `MM_PHONE_MEDIA` (or
//! `LARP_PHONE_MEDIA`); the variable may be set at any time, for example by
//! a plugin loaded after the layer started. The layer starts the helper the
//! first time the title draws a phone-sized target, as
//! `<helper> <process id> native-home`, and talks to it over its standard
//! input and output:
//!
//! - helper to layer: `1` and 512 x 1024 x 4 bytes of RGBA, a new picture;
//!   `3`, the app was opened (from the mod's tile on the phone); `2`, the
//!   app closed.
//! - layer to helper: `1` open, `2` up, `3` down, `4` left, `5` right,
//!   `6` select, `7` back, `8` the X button.
//!
//! While the app is open, each time a list moves off a phone-sized target
//! (or closes) the newest picture is copied into it, and the pad's d-pad,
//! A, B and X (and the keyboard keys bound to them) go to the app instead of
//! the title. Nothing changes while no helper is named.

use crate::{barriers, descriptor::RtvRecord, host::HostList};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

const WIDTH: u32 = 512;
const HEIGHT: u32 = 1024;
const ROW: u32 = WIDTH * 4;
const PICTURE: usize = (ROW * HEIGHT) as usize;

/// The helper named by the environment, once it is.
static HELPER: OnceLock<PathBuf> = OnceLock::new();
/// When the environment was last read for it (milliseconds since start).
static LOOKED: AtomicU64 = AtomicU64::new(0);
static STARTED: AtomicBool = AtomicBool::new(false);
static OPEN: AtomicBool = AtomicBool::new(false);
/// The newest picture.
static LATEST: RwLock<Option<Arc<[u8]>>> = RwLock::new(None);
/// The helper's standard input.
static KEYS: Mutex<Option<ChildStdin>> = Mutex::new(None);
/// Pad buttons held the last poll, and buttons kept from the title until
/// they are let go (the press that closed the app).
static HELD: AtomicU32 = AtomicU32::new(0);
static KEPT: AtomicU32 = AtomicU32::new(0);
/// Phone-sized targets seen (logged once each, up to a few).
static SEEN: Mutex<Vec<usize>> = Mutex::new(Vec::new());
static PAINTED: AtomicU64 = AtomicU64::new(0);
/// When a phone-sized target was last drawn (ms since start): the phone is out.
static PHONE_DRAWN: AtomicU64 = AtomicU64::new(0);
/// The phone counts as put away when its screen is not drawn for this long.
const PHONE_GONE_MS: u64 = 750;

fn since_start() -> u64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// Whether a helper is named: the environment is read at most once a second
/// until it is.
pub(crate) fn wanted() -> bool {
    static ANNOUNCED: std::sync::Once = std::sync::Once::new();
    ANNOUNCED.call_once(|| {
        // Tells plugins (a bridge that would show the app in a window of its
        // own) that the layer paints phone apps itself.
        // SAFETY: as `VKD3D_CONFIG` in `pipeline::blobs`: set once, early, and
        // read by plugins through the system's own environment calls.
        unsafe { std::env::set_var("PHONE_MEDIA_RENDERER", "larp") };
    });
    if HELPER.get().is_some() {
        return true;
    }
    let now = since_start();
    let last = LOOKED.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 1000 || LOOKED.compare_exchange(last, now.max(1), Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return false;
    }
    let named = ["MM_PHONE_MEDIA", "LARP_PHONE_MEDIA"]
        .iter()
        .find_map(|name| std::env::var_os(name).filter(|v| !v.is_empty()).map(|v| (*name, PathBuf::from(v))));
    let Some((name, path)) = named else { return false };
    tracing::info!(variable = name, helper = %path.display(), "phone media: a helper is named");
    let _ = HELPER.set(path);
    true
}

fn send(key: u8) {
    let mut keys = KEYS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(input) = keys.as_mut()
        && (input.write_all(&[key]).is_err() || input.flush().is_err())
    {
        tracing::warn!("phone media: the helper stopped taking input");
        *keys = None;
    }
}

/// Starts the helper, once.
fn start() {
    let Some(path) = HELPER.get() else { return };
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let mut command = Command::new(path);
    command
        .arg(std::process::id().to_string())
        .arg("native-home")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = path.parent() {
        command.current_dir(dir);
    }
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            tracing::warn!(helper = %path.display(), error = %e, "phone media: the helper did not start");
            return;
        }
    };
    tracing::info!(helper = %path.display(), pid = child.id(), "phone media: helper started");
    *KEYS.lock().unwrap_or_else(|e| e.into_inner()) = child.stdin.take();
    let Some(mut output) = child.stdout.take() else { return };
    let spawned = std::thread::Builder::new().name("larp-phone-media".into()).spawn(move || {
        let ended = read(&mut output, std::time::Instant::now());
        OPEN.store(false, Ordering::Release);
        *KEYS.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let _ = child.kill();
        let _ = child.wait();
        tracing::info!(reason = %ended.err().map_or("closed its output".to_owned(), |e| e.to_string()), "phone media: helper ended");
    });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "phone media: no thread for the helper");
    }
}

/// The helper's messages, until it closes its output.
fn read(output: &mut impl Read, started: std::time::Instant) -> std::io::Result<()> {
    let mut tag = [0u8; 1];
    loop {
        if output.read(&mut tag)? == 0 {
            return Ok(());
        }
        match tag[0] {
            1 => {
                let mut picture = vec![0u8; PICTURE];
                output.read_exact(&mut picture)?;
                *LATEST.write().unwrap_or_else(|e| e.into_inner()) = Some(picture.into());
            }
            // A helper may report a launch left from the last session as it
            // starts (Palmshift counts launches in its script's saved data).
            3 if started.elapsed() < std::time::Duration::from_secs(5) => {
                tracing::info!("phone media: a launch at the helper's start ignored (left from before)");
            }
            3 => {
                tracing::info!("phone media: the app was opened");
                PHONE_DRAWN.store(since_start(), Ordering::Relaxed);
                OPEN.store(true, Ordering::Release);
                send(1);
            }
            2 => {
                tracing::info!("phone media: the app closed");
                OPEN.store(false, Ordering::Release);
                // The press that closed it stays away from the title until it is let go.
                KEPT.store(HELD.load(Ordering::Relaxed), Ordering::Relaxed);
            }
            other => tracing::debug!(tag = other, "phone media: unknown message from the helper"),
        }
    }
}

/// The 8-bit RGBA format to copy the picture as, if `view` is a phone-sized
/// 2D target, and its mip.
fn phone_sized(view: &RtvRecord) -> Option<(Arc<crate::resource::HostTexture>, DXGI_FORMAT, u32)> {
    let desc = view.desc()?;
    if desc.ViewDimension != D3D12_RTV_DIMENSION_TEXTURE2D {
        return None;
    }
    // SAFETY: the union member the view dimension names.
    let mip = unsafe { desc.Anonymous.Texture2D.MipSlice };
    let texture = crate::resource::host_copy_made(view.resource)?;
    // SAFETY: a live texture.
    let made = unsafe { texture.texture.GetDesc() };
    if made.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || made.Width >> mip != u64::from(WIDTH)
        || made.Height >> mip != HEIGHT
        || made.DepthOrArraySize != 1
        || made.SampleDesc.Count != 1
    {
        return None;
    }
    let format = match made.Format {
        DXGI_FORMAT_R8G8B8A8_TYPELESS => DXGI_FORMAT_R8G8B8A8_UNORM,
        f @ (DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB) => f,
        _ => return None,
    };
    Some((texture, format, mip))
}

/// A list is moving off `views` (or closing): while the app is open, the
/// newest picture goes into each phone-sized target among them.
pub(crate) fn leaving(list: &HostList, views: &[RtvRecord]) {
    if views.is_empty() || !wanted() {
        return;
    }
    for view in views {
        let Some((texture, format, mip)) = phone_sized(view) else { continue };
        let key = Arc::as_ptr(&texture) as usize;
        {
            let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
            if !seen.contains(&key) && seen.len() < 16 {
                seen.push(key);
                tracing::info!(target = seen.len(), format = format.0, mip, "phone media: a phone-sized target");
            }
        }
        PHONE_DRAWN.store(since_start(), Ordering::Relaxed);
        start();
        if !OPEN.load(Ordering::Acquire) {
            continue;
        }
        let Some(picture) = LATEST.read().unwrap_or_else(|e| e.into_inner()).clone() else { continue };
        paint(list, &texture.texture, format, mip, &picture);
    }
}

fn paint(list: &HostList, texture: &ID3D12Resource, format: DXGI_FORMAT, mip: u32, picture: &[u8]) {
    let Some(host) = crate::host::host() else { return };
    let Some((buffer, data)) = list.upload(host, PICTURE as u64) else {
        tracing::warn!("phone media: no upload memory for the picture");
        return;
    };
    // SAFETY: a mapped buffer of PICTURE bytes, written before the list runs.
    unsafe { std::ptr::copy_nonoverlapping(picture.as_ptr(), data, PICTURE) };
    let [into_copy, back] = barriers::around(texture, [mip, 1, 0, 1, 0, 1], barriers::LAYOUT_RENDER_TARGET, barriers::ACCESS_COPY_DEST);
    let to = D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: borrowed for the call; the location does not release it.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: mip },
    };
    let from = D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above; the list holds the buffer until it is reset.
        pResource: unsafe { std::mem::transmute_copy(&buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: format, Width: WIDTH, Height: HEIGHT, Depth: 1, RowPitch: ROW },
            },
        },
    };
    barriers::record_textures(&list.list, std::slice::from_ref(&into_copy));
    // SAFETY: an open list; both locations name live resources of the right size.
    unsafe { list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    barriers::record_textures(&list.list, std::slice::from_ref(&back));
    if PAINTED.fetch_add(1, Ordering::Relaxed) == 0 {
        tracing::info!("phone media: the app is on the phone");
    }
}

// Pad buttons (larp-hle's gameinput bits).
const A: u32 = 0x4;
const B: u32 = 0x8;
const X: u32 = 0x10;
const UP: u32 = 0x40;
const DOWN: u32 = 0x80;
const LEFT: u32 = 0x100;
const RIGHT: u32 = 0x200;
const TAKEN: u32 = A | B | X | UP | DOWN | LEFT | RIGHT;

/// The pad's buttons as the title should see them. While the app is open
/// the d-pad, A, B and X go to the app (each press once) and are taken from
/// the title; the sticks stay the title's (the player can walk with the
/// phone out). The second value is kept for callers that would hold the
/// left stick still; it is always false.
pub fn filter_pad(buttons: u32) -> (u32, bool) {
    let before = HELD.swap(buttons, Ordering::Relaxed);
    let kept = KEPT.load(Ordering::Relaxed) & buttons;
    KEPT.store(kept, Ordering::Relaxed);
    // The phone was put away with the app open (by a button the app does
    // not see, a cutscene, a call...): close the app, give the pad back.
    if OPEN.load(Ordering::Acquire)
        && since_start().saturating_sub(PHONE_DRAWN.load(Ordering::Relaxed)) > PHONE_GONE_MS
        && OPEN.swap(false, Ordering::AcqRel)
    {
        tracing::info!("phone media: the phone was put away; the app is closed and the pad is the title's again");
        send(0);
    }
    if !OPEN.load(Ordering::Acquire) {
        return (buttons & !kept, false);
    }
    let pressed = buttons & !before;
    for (bit, key) in [(UP, 2), (DOWN, 3), (LEFT, 4), (RIGHT, 5), (A, 6), (B, 7), (X, 8)] {
        if pressed & bit != 0 {
            send(key);
        }
    }
    (buttons & !TAKEN, false)
}
