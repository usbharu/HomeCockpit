#![cfg_attr(not(test), no_std)]

pub mod matrix;
pub mod packetization;
pub mod usb_state;

#[cfg(test)]
mod usb_state_tests {
    use super::usb_state::{UsbBusState, UsbConnectionStep, UsbLinkState, UsbReadStep};

    fn connect(bus: &UsbBusState) -> UsbLinkState {
        let mut link = UsbLinkState::new();
        bus.on_reset();
        bus.on_configured(true);
        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::WaitConnection
        );
        assert_eq!(
            link.on_wait_connection_complete(bus.snapshot()),
            UsbConnectionStep::Connected
        );
        assert!(link.usb_active());
        assert!(!link.usb_faulted());
        link
    }

    #[test]
    fn initial_reset_then_configure_connects_without_disconnect_bounce() {
        let bus = UsbBusState::new();
        let mut link = UsbLinkState::new();
        bus.on_reset();
        bus.on_configured(true);

        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::WaitConnection
        );
        assert_eq!(
            link.on_wait_connection_complete(bus.snapshot()),
            UsbConnectionStep::Connected
        );
        assert!(link.usb_active());

        // The reset generation was recorded on connection; the next read must
        // not report a spurious UsbDisconnected.
        assert_eq!(link.on_read_start(bus.snapshot()), UsbReadStep::ReadUsb);
        assert!(link.usb_active());
        assert!(!link.usb_faulted());
    }

    #[test]
    fn reset_configured_false_and_enabled_false_disconnect_active_link() {
        let bus = UsbBusState::new();
        let mut link = connect(&bus);
        bus.on_reset();
        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::Disconnected
        );
        assert!(!link.usb_active());
        assert!(!link.usb_faulted());

        let bus = UsbBusState::new();
        let mut link = connect(&bus);
        bus.on_configured(false);
        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::Disconnected
        );
        assert!(!link.usb_active());
        assert!(!link.usb_faulted());

        let bus = UsbBusState::new();
        let mut link = connect(&bus);
        bus.on_enabled(false);
        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::Disconnected
        );
        assert!(!link.usb_active());
        assert!(!link.usb_faulted());
    }

    #[test]
    fn fast_reset_and_configure_after_disconnect_is_detected_by_generation() {
        let bus = UsbBusState::new();
        let mut link = connect(&bus);
        bus.on_reset();
        bus.on_configured(true);

        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::Disconnected
        );
        assert!(!link.usb_active());
        assert!(!link.usb_faulted());

        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::WaitConnection
        );
        assert_eq!(
            link.on_wait_connection_complete(bus.snapshot()),
            UsbConnectionStep::Connected
        );
        assert!(link.usb_active());
        assert_eq!(link.on_read_start(bus.snapshot()), UsbReadStep::ReadUsb);
    }

    #[test]
    fn suspend_reports_disconnect_without_fault_and_resumes_automatically() {
        let bus = UsbBusState::new();
        let mut link = connect(&bus);
        let generation = bus.snapshot().disconnect_gen;
        bus.on_suspended(true);

        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::Disconnected
        );
        assert!(!link.usb_active());
        assert!(!link.usb_faulted());
        assert_eq!(bus.snapshot().disconnect_gen, generation);

        // While suspended, only UART is polled; wait_connection is not entered.
        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::WaitUartOnly
        );

        bus.on_suspended(false);
        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::WaitConnection
        );
        assert_eq!(
            link.on_wait_connection_complete(bus.snapshot()),
            UsbConnectionStep::Connected
        );
        assert!(link.usb_active());
        assert!(!link.usb_faulted());
        assert_eq!(link.on_read_start(bus.snapshot()), UsbReadStep::ReadUsb);
        assert_eq!(bus.snapshot().disconnect_gen, generation);
    }

    #[test]
    fn faulted_usb_recovers_on_reset_configured_false_and_enabled_false() {
        let bus = UsbBusState::new();
        let mut link = connect(&bus);
        link.mark_faulted();
        assert!(link.usb_faulted());
        bus.on_reset();
        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::Disconnected
        );
        assert!(!link.usb_active());
        assert!(!link.usb_faulted());

        let bus = UsbBusState::new();
        let mut link = connect(&bus);
        link.mark_faulted();
        bus.on_configured(false);
        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::Disconnected
        );
        assert!(!link.usb_active());
        assert!(!link.usb_faulted());

        let bus = UsbBusState::new();
        let mut link = connect(&bus);
        link.mark_faulted();
        bus.on_enabled(false);
        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::Disconnected
        );
        assert!(!link.usb_active());
        assert!(!link.usb_faulted());
    }

    #[test]
    fn write_during_or_after_suspend_never_marks_usb_faulted() {
        let bus = UsbBusState::new();
        let mut link = connect(&bus);
        bus.on_suspended(true);
        assert!(link.on_write_start(bus.is_suspended()));
        assert!(!link.usb_active());
        assert!(!link.usb_faulted());

        let bus = UsbBusState::new();
        let mut link = connect(&bus);
        assert!(!link.on_write_start(bus.is_suspended()));
        bus.on_suspended(true);
        assert!(link.on_write_timeout(bus.is_suspended()));
        assert!(!link.usb_active());
        assert!(!link.usb_faulted());

        let bus = UsbBusState::new();
        let mut link = connect(&bus);
        assert!(!link.on_write_timeout(false));
        assert!(!link.usb_active());
        assert!(link.usb_faulted());
        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::ObserveFaulted
        );
    }

    #[test]
    fn wait_again_falls_back_and_faulted_suspend_waits_uart_then_observes() {
        let bus = UsbBusState::new();
        let mut link = UsbLinkState::new();
        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::WaitConnection
        );
        assert_eq!(
            link.on_wait_connection_complete(bus.snapshot()),
            UsbConnectionStep::WaitAgain
        );
        assert!(!link.usb_active());

        bus.on_configured(true);
        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::WaitConnection
        );
        assert_eq!(
            link.on_wait_connection_complete(bus.snapshot()),
            UsbConnectionStep::Connected
        );
        assert!(link.usb_active());

        let bus = UsbBusState::new();
        let mut link = connect(&bus);
        link.mark_faulted();
        bus.on_suspended(true);
        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::WaitUartOnly
        );
        assert!(link.usb_faulted());

        bus.on_suspended(false);
        assert_eq!(
            link.on_read_start(bus.snapshot()),
            UsbReadStep::ObserveFaulted
        );
        assert!(link.usb_faulted());
    }
}
