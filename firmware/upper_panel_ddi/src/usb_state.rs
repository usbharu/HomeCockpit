//! USB link state tracking independent of the embassy USB device.
//!
//! `UsbBusState` is the single-writer atomic view updated by the USB event
//! handler. `UsbLinkState` is a pure state machine consumed by the transport
//! reader/writer so host tests can cover reset, configuration, and suspend
//! transitions without hardware.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Snapshot of the atomic USB bus state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UsbBusSnapshot {
    /// Incremented for disconnect/reset/enabled(false)/configured(false)
    /// events. `configured(true)` and suspend/resume do not change it.
    pub disconnect_gen: u32,
    pub configured: bool,
    pub suspended: bool,
}

/// Atomic bus state updated by the USB event handler.
///
/// `usb_task` and `imcp_task` run on the same single-threaded cooperative
/// executor. Event handler stores use `Release` and snapshot loads use
/// `Acquire` so the transport sees the latest bus generation/configuration
/// across task yields without requiring multi-core RMW atomics.
pub struct UsbBusState {
    disconnect_gen: AtomicU32,
    configured: AtomicBool,
    suspended: AtomicBool,
}

impl UsbBusState {
    pub const fn new() -> Self {
        Self {
            disconnect_gen: AtomicU32::new(0),
            configured: AtomicBool::new(false),
            suspended: AtomicBool::new(false),
        }
    }

    pub fn snapshot(&self) -> UsbBusSnapshot {
        UsbBusSnapshot {
            disconnect_gen: self.disconnect_gen.load(Ordering::Acquire),
            configured: self.configured.load(Ordering::Acquire),
            suspended: self.suspended.load(Ordering::Acquire),
        }
    }

    pub fn is_suspended(&self) -> bool {
        self.suspended.load(Ordering::Acquire)
    }

    fn increment_disconnect_gen(&self) {
        let next = self.disconnect_gen.load(Ordering::Relaxed).wrapping_add(1);
        self.disconnect_gen.store(next, Ordering::Release);
    }

    /// `enabled(false)` means the USB device was disabled.
    pub fn on_enabled(&self, enabled: bool) {
        if !enabled {
            self.configured.store(false, Ordering::Release);
            self.suspended.store(false, Ordering::Release);
            self.increment_disconnect_gen();
        }
    }

    /// USB bus reset.
    pub fn on_reset(&self) {
        self.configured.store(false, Ordering::Release);
        self.suspended.store(false, Ordering::Release);
        self.increment_disconnect_gen();
    }

    /// Host changed the configuration state.
    pub fn on_configured(&self, configured: bool) {
        if configured {
            self.configured.store(true, Ordering::Release);
            self.suspended.store(false, Ordering::Release);
        } else {
            self.configured.store(false, Ordering::Release);
            self.increment_disconnect_gen();
        }
    }

    /// Suspend/resume only updates the suspend flag; it never invalidates the
    /// configuration or increments the disconnect generation.
    pub fn on_suspended(&self, suspended: bool) {
        self.suspended.store(suspended, Ordering::Release);
    }
}

impl Default for UsbBusState {
    fn default() -> Self {
        Self::new()
    }
}

/// What the transport reader should do next for a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbReadStep {
    /// Report `UsbDisconnected` and clear active/faulted state.
    Disconnected,
    /// Read the USB CDC receiver.
    ReadUsb,
    /// Observe the faulted USB receiver while keeping UART live.
    ObserveFaulted,
    /// Suspended without an active link: wait only on UART.
    WaitUartOnly,
    /// Wait for endpoint connection, then re-check the bus snapshot.
    WaitConnection,
}

/// Result of re-checking the bus snapshot after `wait_connection`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbConnectionStep {
    Connected,
    /// Re-check the bus state and wait again without emitting a disconnection.
    WaitAgain,
}

/// Pure transport-side link state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UsbLinkState {
    usb_active: bool,
    usb_faulted: bool,
    last_seen_disconnect_gen: u32,
}

impl UsbLinkState {
    pub const fn new() -> Self {
        Self {
            usb_active: false,
            usb_faulted: false,
            last_seen_disconnect_gen: 0,
        }
    }

    pub const fn usb_active(&self) -> bool {
        self.usb_active
    }

    pub const fn usb_faulted(&self) -> bool {
        self.usb_faulted
    }

    pub const fn last_seen_disconnect_gen(&self) -> u32 {
        self.last_seen_disconnect_gen
    }

    /// Evaluate the bus snapshot at the start of a transport read.
    pub fn on_read_start(&mut self, snapshot: UsbBusSnapshot) -> UsbReadStep {
        if snapshot.disconnect_gen != self.last_seen_disconnect_gen {
            self.last_seen_disconnect_gen = snapshot.disconnect_gen;
            if self.usb_active || self.usb_faulted {
                self.usb_active = false;
                self.usb_faulted = false;
                return UsbReadStep::Disconnected;
            }
        }

        if self.usb_active && snapshot.suspended {
            // Suspend disables no endpoint in embassy-usb, so report one
            // disconnect transition while leaving usb_faulted false.
            self.usb_active = false;
            return UsbReadStep::Disconnected;
        }

        if self.usb_active {
            return UsbReadStep::ReadUsb;
        }

        if snapshot.suspended {
            return UsbReadStep::WaitUartOnly;
        }

        if self.usb_faulted {
            return UsbReadStep::ObserveFaulted;
        }

        UsbReadStep::WaitConnection
    }

    /// Re-check the bus state after `wait_connection` completed.
    pub fn on_wait_connection_complete(&mut self, snapshot: UsbBusSnapshot) -> UsbConnectionStep {
        self.last_seen_disconnect_gen = snapshot.disconnect_gen;
        if snapshot.configured && !snapshot.suspended {
            self.usb_active = true;
            self.usb_faulted = false;
            UsbConnectionStep::Connected
        } else {
            UsbConnectionStep::WaitAgain
        }
    }

    pub fn on_usb_read_disconnected(&mut self) {
        self.usb_active = false;
        self.usb_faulted = false;
    }

    pub fn clear_active_faulted(&mut self) {
        self.usb_active = false;
        self.usb_faulted = false;
    }

    pub fn mark_faulted(&mut self) {
        self.usb_active = false;
        self.usb_faulted = true;
    }

    /// Returns true when writing must stop because the bus is suspended.
    pub fn on_write_start(&mut self, suspended: bool) -> bool {
        if suspended {
            self.usb_active = false;
            self.usb_faulted = false;
            true
        } else {
            false
        }
    }

    /// Returns true when a timeout happened while suspended and the link was
    /// cleared without entering the faulted state.
    pub fn on_write_timeout(&mut self, suspended: bool) -> bool {
        self.usb_active = false;
        if suspended {
            self.usb_faulted = false;
            true
        } else {
            self.usb_faulted = true;
            false
        }
    }
}
