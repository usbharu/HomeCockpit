use core::sync::atomic::{AtomicBool, Ordering};

use defmt::warn;
use embassy_futures::select::select;
use embassy_rp::{gpio::Output, peripherals::USB, usb::Driver as UsbDriver};
use embassy_time::{Duration, with_timeout};
use embassy_usb::{
    class::cdc_acm::{BufferedReceiver, CdcAcmError, Sender},
    driver::EndpointError,
};
use embedded_io_async::{Read, Write};
use imcp_embedded::{ImcpEmbedded, RpUartCarrierSense};
use upper_panel_ddi::packetization::{
    TRANSPORT_RX_CHUNK_SIZE, needs_zero_length_packet, next_packet_len,
};

pub use upper_panel_ddi::packetization::USB_MAX_PACKET_SIZE;

const USB_WRITE_TIMEOUT: Duration = Duration::from_millis(100);
// 115200 baud ImcpEmbedded worst path is about 137.5 ms (bus idle ~48.4 ms
// + write_all ~53.9 ms + TX completion ~35.2 ms), so keep a wider outer bound.
const UART_WRITE_TIMEOUT: Duration = Duration::from_millis(200);

type UsbDriverType = UsbDriver<'static, USB>;
type UsbSender = Sender<'static, UsbDriverType>;
type UsbReceiver = BufferedReceiver<'static, UsbDriverType>;
type UartTransport = ImcpEmbedded<RpUartCarrierSense<'static>, Output<'static>>;

pub enum ReadEvent {
    Data(usize),
    UsbConnected,
    UsbDisconnected,
    UsbIgnoredWhileFaulted,
    UartError,
}

pub enum WriteEvent {
    Sent,
    UsbDisconnected,
    UartError,
}

pub struct ImcpTransport {
    uart: UartTransport,
    usb_sender: UsbSender,
    usb_receiver: UsbReceiver,
    usb_recovery: &'static AtomicBool,
    usb_active: bool,
    usb_faulted: bool,
    fault_discard: [u8; TRANSPORT_RX_CHUNK_SIZE],
}

impl ImcpTransport {
    pub fn new(
        uart: UartTransport,
        usb_sender: UsbSender,
        usb_receiver: UsbReceiver,
        usb_recovery: &'static AtomicBool,
    ) -> Self {
        Self {
            uart,
            usb_sender,
            usb_receiver,
            usb_recovery,
            usb_active: false,
            usb_faulted: false,
            fault_discard: [0; TRANSPORT_RX_CHUNK_SIZE],
        }
    }

    pub async fn read(&mut self, buf: &mut [u8]) -> ReadEvent {
        if self.usb_recovery.load(Ordering::Acquire) {
            self.usb_recovery.store(false, Ordering::Release);
            let was_usb = self.usb_active || self.usb_faulted;
            self.usb_active = false;
            self.usb_faulted = false;
            if was_usb {
                warn!("usb reset/configuration event; reopening USB transport");
                return ReadEvent::UsbDisconnected;
            }
        }

        if self.usb_active {
            return self.read_usb(buf).await;
        }

        if self.usb_faulted {
            // wait_connection() only waits for endpoint enablement, which may
            // remain true after a write-side BufferOverflow. Observe an actual
            // disconnect before attempting USB again, while UART stays live.
            return match select(
                self.usb_receiver.read(&mut self.fault_discard),
                self.uart.read(buf),
            )
            .await
            {
                embassy_futures::select::Either::First(Ok(_)) => ReadEvent::UsbIgnoredWhileFaulted,
                embassy_futures::select::Either::First(Err(CdcAcmError::NotConnected)) => {
                    self.usb_faulted = false;
                    ReadEvent::UsbDisconnected
                }
                embassy_futures::select::Either::Second(Ok(size)) => ReadEvent::Data(size),
                embassy_futures::select::Either::Second(Err(error)) => {
                    warn!("uart read error {:?}", error);
                    ReadEvent::UartError
                }
            };
        }

        // Endpoint enablement is the CDC connection signal. DTR, RTS, and line
        // coding are intentionally ignored because IMCP carries raw framed data.
        match select(self.usb_receiver.wait_connection(), self.uart.read(buf)).await {
            embassy_futures::select::Either::First(()) => {
                self.usb_active = true;
                ReadEvent::UsbConnected
            }
            embassy_futures::select::Either::Second(Ok(size)) => ReadEvent::Data(size),
            embassy_futures::select::Either::Second(Err(error)) => {
                warn!("uart read error {:?}", error);
                ReadEvent::UartError
            }
        }
    }

    pub async fn write_frame(&mut self, data: &[u8]) -> WriteEvent {
        if self.usb_active {
            return self.write_usb_frame(data).await;
        }

        let uart_write =
            with_timeout(UART_WRITE_TIMEOUT, Write::write_all(&mut self.uart, data)).await;
        match uart_write {
            Ok(Ok(())) => WriteEvent::Sent,
            Ok(Err(error)) => {
                warn!("uart write error {:?}", error);
                WriteEvent::UartError
            }
            Err(_) => {
                warn!("uart write timed out");
                WriteEvent::UartError
            }
        }
    }

    async fn read_usb(&mut self, buf: &mut [u8]) -> ReadEvent {
        match self.usb_receiver.read(buf).await {
            Ok(size) => ReadEvent::Data(size),
            Err(CdcAcmError::NotConnected) => {
                self.usb_active = false;
                self.usb_faulted = false;
                ReadEvent::UsbDisconnected
            }
        }
    }

    async fn write_usb_frame(&mut self, data: &[u8]) -> WriteEvent {
        let packet_size = self.usb_sender.max_packet_size() as usize;
        if packet_size == 0 {
            warn!("usb sender reported zero packet size");
            self.usb_active = false;
            self.usb_faulted = true;
            return WriteEvent::UsbDisconnected;
        }

        let mut offset = 0;
        while offset < data.len() {
            let packet_len = next_packet_len(data.len(), offset, packet_size);
            match with_timeout(
                USB_WRITE_TIMEOUT,
                self.usb_sender
                    .write_packet(&data[offset..offset + packet_len]),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return self.handle_usb_write_error(error),
                Err(_) => return self.handle_usb_write_timeout(),
            }
            offset += packet_len;
        }

        if needs_zero_length_packet(data.len(), packet_size) {
            match with_timeout(USB_WRITE_TIMEOUT, self.usb_sender.write_packet(&[])).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return self.handle_usb_write_error(error),
                Err(_) => return self.handle_usb_write_timeout(),
            }
        }

        WriteEvent::Sent
    }

    fn handle_usb_write_timeout(&mut self) -> WriteEvent {
        warn!("usb write timed out");
        self.usb_active = false;
        self.usb_faulted = true;
        WriteEvent::UsbDisconnected
    }

    fn handle_usb_write_error(&mut self, error: EndpointError) -> WriteEvent {
        match error {
            EndpointError::Disabled => {
                self.usb_active = false;
                self.usb_faulted = false;
                WriteEvent::UsbDisconnected
            }
            EndpointError::BufferOverflow => {
                warn!("usb write buffer overflow");
                // A write-side endpoint failure can leave the CDC endpoint
                // unusable while it still reports as connected. Fall back to
                // UART so the IMCP task can restart instead of spinning on
                // repeated USB errors.
                self.usb_active = false;
                self.usb_faulted = true;
                WriteEvent::UsbDisconnected
            }
        }
    }
}
