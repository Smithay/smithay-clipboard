//! Receive copy-only URI drops on the same wl_data_device as the clipboard.
use std::collections::HashMap;
use std::io::{self, Error, ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use sctk::data_device_manager::data_device::{DataDeviceData, DataDeviceHandler};
use sctk::data_device_manager::data_offer::DragOffer;
use sctk::reexports::calloop::timer::{TimeoutAction, Timer};
use sctk::reexports::calloop::{PostAction, RegistrationToken};
use sctk::reexports::client::protocol::wl_data_device::WlDataDevice;
use sctk::reexports::client::protocol::wl_data_device_manager::DndAction;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{Connection, Proxy, QueueHandle};

use crate::state::{State, set_non_blocking};

const MIME: &str = "text/uri-list";
const MAX_BYTES: usize = 16 * 1024 * 1024;

// egui-winit owns the clipboard. Match the application's window to events on
// its worker by wl_surface identity. The pointer is never dereferenced.
static TARGETS: LazyLock<Mutex<HashMap<usize, Weak<Target>>>> = LazyLock::new(Mutex::default);

struct Target {
    wake: Box<dyn Fn() + Send + Sync>,
    pending: Mutex<Option<io::Result<String>>>,
}

/// A subscription to completed URI-list drops on a live Wayland window.
pub struct UriDrops {
    surface: usize,
    target: Arc<Target>,
}

impl UriDrops {
    pub fn attach(
        window: &impl HasWindowHandle,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Option<Self> {
        let RawWindowHandle::Wayland(handle) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        let surface = handle.surface.as_ptr() as usize;
        let target = Arc::new(Target {
            wake: Box::new(wake),
            pending: Mutex::default(),
        });
        TARGETS
            .lock()
            .unwrap()
            .insert(surface, Arc::downgrade(&target));
        Some(Self { surface, target })
    }

    pub fn take(&self) -> Option<io::Result<String>> {
        self.target.pending.lock().unwrap().take()
    }
}

impl Drop for UriDrops {
    fn drop(&mut self) {
        TARGETS.lock().unwrap().remove(&self.surface);
    }
}

fn target_for(offer: &DragOffer) -> Option<Arc<Target>> {
    let surface = offer.surface.id().as_ptr() as usize;
    TARGETS.lock().unwrap().get(&surface)?.upgrade()
}

fn drag(device: &WlDataDevice) -> Option<DragOffer> {
    device.data::<DataDeviceData>()?.drag_offer()
}

fn accept_uris(device: &WlDataDevice) {
    let Some(offer) = drag(device) else { return };
    if target_for(&offer).is_some()
        && offer.with_mime_types(|types| types.iter().any(|t| t == MIME))
    {
        offer.accept_mime_type(offer.serial, Some(MIME.into()));
        offer.set_actions(DndAction::Copy, DndAction::Copy);
    } else {
        offer.accept_mime_type(offer.serial, None);
    }
}

impl DataDeviceHandler for State {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        device: &WlDataDevice,
        _: f64,
        _: f64,
        _: &WlSurface,
    ) {
        accept_uris(device);
    }

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        device: &WlDataDevice,
        _: f64,
        _: f64,
    ) {
        // A late rejection from the previous surface can clear Mutter's
        // selected action after enter. Reaffirm the current target on motion.
        accept_uris(device);
    }

    fn drop_performed(&mut self, _: &Connection, _: &QueueHandle<Self>, device: &WlDataDevice) {
        let Some(offer) = drag(device) else { return };
        let Some(target) = target_for(&offer) else {
            offer.destroy();
            return;
        };
        if (offer.inner().version() >= 3 && offer.selected_action != DndAction::Copy)
            || !offer.with_mime_types(|types| types.iter().any(|t| t == MIME))
        {
            offer.destroy();
            return;
        }
        // Like the viewer, keep only the latest pending open request.
        if let Some(old) = self.transfer.take() {
            self.loop_handle.remove(old.reader);
            self.loop_handle.remove(old.timer);
            if old.offer.inner().is_alive() {
                old.offer.destroy();
            }
        }
        match self.receive_uris(&offer) {
            Ok((reader, timer)) => {
                self.transfer = Some(Transfer {
                    reader,
                    timer,
                    offer,
                    target,
                })
            }
            Err(e) => complete(offer, &target, Err(e)),
        }
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}
    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}
}

pub(crate) struct Transfer {
    reader: RegistrationToken,
    timer: RegistrationToken,
    offer: DragOffer,
    target: Arc<Target>,
}

fn complete(offer: DragOffer, target: &Target, result: io::Result<String>) {
    if offer.inner().is_alive() {
        if result.is_ok() {
            offer.finish();
        }
        offer.destroy();
    }
    *target.pending.lock().unwrap() = Some(result);
    (target.wake)();
}

impl State {
    // Never block the clipboard event loop waiting for another client.
    fn receive_uris(
        &self,
        offer: &DragOffer,
    ) -> io::Result<(RegistrationToken, RegistrationToken)> {
        let pipe = offer.receive(MIME.into())?;
        set_non_blocking(pipe.as_raw_fd())?;
        let mut bytes = Vec::new();
        let reader = self
            .loop_handle
            .insert_source(pipe, move |_, file, state| {
                let mut buffer = [0; 8192];
                let result = loop {
                    match (&**file).read(&mut buffer) {
                        Ok(0) => {
                            break String::from_utf8(std::mem::take(&mut bytes))
                                .map_err(|e| Error::new(ErrorKind::InvalidData, e));
                        }
                        Ok(n) if bytes.len() + n <= MAX_BYTES => {
                            bytes.extend_from_slice(&buffer[..n])
                        }
                        Ok(_) => {
                            break Err(Error::new(ErrorKind::InvalidData, "URI list too large"));
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => return PostAction::Continue,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) => break Err(e),
                    }
                };
                if let Some(t) = state.transfer.take() {
                    state.loop_handle.remove(t.timer);
                    complete(t.offer, &t.target, result);
                }
                PostAction::Remove
            })
            .map_err(Error::other)?;
        let timer = Timer::from_duration(Duration::from_secs(5));
        let timer = self
            .loop_handle
            .insert_source(timer, |_, _, state| {
                if let Some(t) = state.transfer.take() {
                    state.loop_handle.remove(t.reader);
                    complete(t.offer, &t.target, Err(ErrorKind::TimedOut.into()));
                }
                TimeoutAction::Drop
            })
            .map_err(|e| {
                self.loop_handle.remove(reader);
                Error::other(e.to_string())
            })?;
        Ok((reader, timer))
    }
}
