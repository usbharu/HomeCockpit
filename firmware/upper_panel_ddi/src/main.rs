#![no_std]
#![no_main]

#[cfg(all(feature = "rp2040", feature = "rp235x"))]
compile_error!("features `rp2040` and `rp235x` are mutually exclusive; enable exactly one MCU");

#[cfg(not(any(feature = "rp2040", feature = "rp235x")))]
compile_error!("enable either the `rp2040` or the `rp235x` feature for the firmware binary");

use core::{
    convert::Infallible,
    sync::atomic::{AtomicU32, Ordering},
};

mod transport;

use defmt::{debug, info, warn};
use embassy_executor::Spawner;
use embassy_futures::select::{Either3, select, select3};
use embassy_rp::{
    Peri, bind_interrupts,
    gpio::{Input, Level, Output},
    pac::UART0,
    peripherals::{UART0, USB},
    uart::{BufferedUart, Config},
    usb::{Driver as UsbDriver, InterruptHandler as UsbInterruptHandler},
    watchdog::Watchdog,
};
#[cfg(feature = "rp2040")]
use embassy_rp::{clocks::RoscRng, flash::Flash, mode::Blocking, peripherals::FLASH};
#[cfg(feature = "rp235x")]
use embassy_rp::{
    otp,
    peripherals::{FLASH, TRNG},
    trng::{Config as TrngConfig, InterruptHandler as TrngInterruptHandler, Trng},
};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, channel::Channel, mutex::Mutex};
use embassy_time::{Duration, Instant, Timer};
use embassy_usb::class::cdc_acm::{CdcAcmClass, State as CdcState};
use embassy_usb::{Builder, Config as UsbConfig, UsbDevice};
use hcp::{Capabilities, DeviceKind, Version};
use homecockpit_firmware_base::{
    DeviceDescriptor, DeviceRuntimeState, FEATURE_CONTROL_EVENTS, MasterApplicationEffect,
    apply_master_application_frame, build_button_control_event, build_device_hello_packet,
    control_id_from_matrix_position, encode_set_frame, try_assign_address_from_frame,
    try_release_address_from_frame,
};
use imcp::{
    ImcpClient,
    channel::Receiver as ImcpReceiver,
    error::{ImcpError, ProtocolError},
    frame::{Frame, FramePayload},
};
use imcp_embassy::{EmbassyReceiver, EmbassySender, new};
use imcp_embedded::{ImcpEmbedded, RpUartCarrierSense};
use static_cell::StaticCell;
use transport::{ImcpTransport, ReadEvent, USB_MAX_PACKET_SIZE, WriteEvent};
use upper_panel_ddi::matrix::{MATRIX_COLUMNS, MATRIX_ROWS, MatrixDebouncer, MatrixScan};
use upper_panel_ddi::packetization::{
    FRAME_CHANNEL_CAPACITY, IMCP_FRAME_BUFFER_SIZE, IMCP_RX_BUFFER_SIZE, PendingRead,
    TRANSPORT_RX_CHUNK_SIZE, can_enqueue_control_event,
};
use upper_panel_ddi::usb_state::UsbBusState;
use {defmt_rtt as _, panic_probe as _};

const BAUD_RATE: u32 = 115200;
// Development-only USB identity. Replace before shipping production firmware.
const USB_VENDOR_ID: u16 = 0xc0de;
const USB_PRODUCT_ID: u16 = 0xcafe;
#[cfg(feature = "rp2040")]
const FLASH_SIZE: usize = 2 * 1024 * 1024;
const PROTOCOL_CHANNEL_CAPACITY: usize = 2;
const CLIENT_RETRY_INTERVAL: Duration = Duration::from_millis(50);
const TASK_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);
const TASK_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(2);
const WATCHDOG_TIMEOUT: Duration = Duration::from_secs(4);

static USB_BUS_STATE: UsbBusState = UsbBusState::new();
static SCAN_HEARTBEAT: AtomicU32 = AtomicU32::new(0);
static IMCP_HEARTBEAT: AtomicU32 = AtomicU32::new(0);
static USB_RECOVERY_HANDLER_CELL: StaticCell<UsbRecoveryHandler> = StaticCell::new();

static RESULT: Mutex<CriticalSectionRawMutex, MatrixScan> = Mutex::new(MatrixScan::new());
static DEVICE_STATE: Mutex<CriticalSectionRawMutex, DeviceRuntimeState> =
    Mutex::new(DeviceRuntimeState::new());

static FRAME_CHANNEL: Channel<CriticalSectionRawMutex, Frame, FRAME_CHANNEL_CAPACITY> =
    Channel::new();
static PROTOCOL_CHANNEL: Channel<CriticalSectionRawMutex, Frame, PROTOCOL_CHANNEL_CAPACITY> =
    Channel::new();

static RX_BUFFER_CELL: StaticCell<[u8; IMCP_RX_BUFFER_SIZE]> = StaticCell::new();
static PARSER_FRAME_BUFFER_CELL: StaticCell<[u8; IMCP_FRAME_BUFFER_SIZE]> = StaticCell::new();
static READ_BUFFER_CELL: StaticCell<[u8; TRANSPORT_RX_CHUNK_SIZE]> = StaticCell::new();
static PENDING_READ_CELL: StaticCell<PendingRead<TRANSPORT_RX_CHUNK_SIZE>> = StaticCell::new();
static USB_RX_BUFFER_CELL: StaticCell<[u8; TRANSPORT_RX_CHUNK_SIZE]> = StaticCell::new();
static USB_CONFIG_DESCRIPTOR_CELL: StaticCell<[u8; 256]> = StaticCell::new();
static USB_BOS_DESCRIPTOR_CELL: StaticCell<[u8; 256]> = StaticCell::new();
static USB_CONTROL_BUFFER_CELL: StaticCell<[u8; 64]> = StaticCell::new();
static CDC_STATE_CELL: StaticCell<CdcState> = StaticCell::new();
static UART_TX_BUF: StaticCell<[u8; TRANSPORT_RX_CHUNK_SIZE]> = StaticCell::new();
static UART_RX_BUF: StaticCell<[u8; TRANSPORT_RX_CHUNK_SIZE]> = StaticCell::new();

bind_interrupts!(struct Irqs {
    UART0_IRQ => embassy_rp::uart::BufferedInterruptHandler<UART0>;
    USBCTRL_IRQ => UsbInterruptHandler<USB>;
    #[cfg(feature = "rp235x")]
    TRNG_IRQ => TrngInterruptHandler<TRNG>;
});

#[derive(Clone, Copy)]
struct DeviceIdentity {
    device_id: u64,
    join_id: u32,
}

struct UsbRecoveryHandler {
    bus: &'static UsbBusState,
}

impl embassy_usb::Handler for UsbRecoveryHandler {
    fn enabled(&mut self, enabled: bool) {
        self.bus.on_enabled(enabled);
    }

    fn reset(&mut self) {
        self.bus.on_reset();
    }

    fn configured(&mut self, configured: bool) {
        self.bus.on_configured(configured);
    }

    fn suspended(&mut self, suspended: bool) {
        self.bus.on_suspended(suspended);
    }
}

fn bump_heartbeat(counter: &AtomicU32) {
    let next = counter.load(Ordering::Relaxed).wrapping_add(1);
    counter.store(next, Ordering::Relaxed);
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let tx_buf = &mut UART_TX_BUF.init([0; TRANSPORT_RX_CHUNK_SIZE])[..];
    let rx_buf = &mut UART_RX_BUF.init([0; TRANSPORT_RX_CHUNK_SIZE])[..];

    let p = embassy_rp::init(Default::default());
    let mut watchdog = Watchdog::new(p.WATCHDOG);
    watchdog.start(WATCHDOG_TIMEOUT);
    #[cfg(feature = "rp2040")]
    let device_identity = initialize_device_identity(p.FLASH);
    #[cfg(feature = "rp235x")]
    let device_identity = initialize_device_identity(p.FLASH, p.TRNG);

    let usb_driver = UsbDriver::new(p.USB, Irqs);
    let mut usb_config = UsbConfig::new(USB_VENDOR_ID, USB_PRODUCT_ID);
    usb_config.manufacturer = Some("HomeCockpit");
    usb_config.product = Some("Upper Panel DDI");
    usb_config.max_power = 100;
    let usb_max_packet_size_0 =
        u8::try_from(USB_MAX_PACKET_SIZE).expect("USB packet size must fit in endpoint 0");
    let usb_max_packet_size =
        u16::try_from(USB_MAX_PACKET_SIZE).expect("USB packet size must fit in CDC endpoint");
    usb_config.max_packet_size_0 = usb_max_packet_size_0;

    let usb_config_descriptor = USB_CONFIG_DESCRIPTOR_CELL.init([0; 256]);
    let usb_bos_descriptor = USB_BOS_DESCRIPTOR_CELL.init([0; 256]);
    let usb_control_buf = USB_CONTROL_BUFFER_CELL.init([0; 64]);
    let cdc_state = CDC_STATE_CELL.init(CdcState::new());
    let mut usb_builder = Builder::new(
        usb_driver,
        usb_config,
        usb_config_descriptor,
        usb_bos_descriptor,
        &mut [],
        usb_control_buf,
    );
    usb_builder.handler(USB_RECOVERY_HANDLER_CELL.init(UsbRecoveryHandler {
        bus: &USB_BUS_STATE,
    }));
    let cdc_class = CdcAcmClass::new(&mut usb_builder, cdc_state, usb_max_packet_size);
    let (usb_sender, usb_receiver) = cdc_class.split();
    let usb_receiver =
        usb_receiver.into_buffered(USB_RX_BUFFER_CELL.init([0; TRANSPORT_RX_CHUNK_SIZE]));
    let usb_device = usb_builder.build();

    spawner.spawn(usb_task(usb_device).expect("failed spawn usb_task"));

    let outputs: [Output<'static>; 8] = [
        Output::new(p.PIN_2, Level::Low),
        Output::new(p.PIN_3, Level::Low),
        Output::new(p.PIN_4, Level::Low),
        Output::new(p.PIN_5, Level::Low),
        Output::new(p.PIN_6, Level::Low),
        Output::new(p.PIN_7, Level::Low),
        Output::new(p.PIN_8, Level::Low),
        Output::new(p.PIN_9, Level::Low),
    ];

    let inputs: [Input<'static>; 5] = [
        Input::new(p.PIN_10, embassy_rp::gpio::Pull::Down),
        Input::new(p.PIN_11, embassy_rp::gpio::Pull::Down),
        Input::new(p.PIN_12, embassy_rp::gpio::Pull::Down),
        Input::new(p.PIN_13, embassy_rp::gpio::Pull::Down),
        Input::new(p.PIN_14, embassy_rp::gpio::Pull::Down),
    ];

    spawner.spawn(scan_matrix(inputs, outputs).expect("failed spawn scan_matrix"));

    let mut config = Config::default();
    config.baudrate = BAUD_RATE;

    let uart = BufferedUart::new(
        p.UART0, p.PIN_0, p.PIN_1, // TX, RX ピン
        Irqs, tx_buf, rx_buf, config,
    );

    let imcp_embedded = ImcpEmbedded::new(
        RpUartCarrierSense::new(uart, UART0),
        None::<Output>,
        BAUD_RATE,
    )
    .expect("failed init imcp embedded");

    let rx_buffer = RX_BUFFER_CELL.init([0; IMCP_RX_BUFFER_SIZE]);
    let parser_frame_buffer = PARSER_FRAME_BUFFER_CELL.init([0; IMCP_FRAME_BUFFER_SIZE]);

    let sender = FRAME_CHANNEL.sender();
    let sender2 = sender;

    let (tx_sender, protocol_receiver) =
        new(PROTOCOL_CHANNEL.sender(), PROTOCOL_CHANNEL.receiver());
    let tx_receiver = PriorityReceiver {
        protocol: protocol_receiver,
        application: FRAME_CHANNEL.receiver(),
    };

    let imcp = ImcpClient::new(tx_receiver, tx_sender, rx_buffer, parser_frame_buffer);
    let imcp_transport =
        ImcpTransport::new(imcp_embedded, usb_sender, usb_receiver, &USB_BUS_STATE);

    spawner
        .spawn(imcp_task(imcp, imcp_transport, device_identity).expect("failed spawn imcp_task"));

    let mut debouncer = MatrixDebouncer::new();
    let mut last_cycle = 0u32;
    let mut last_scan_heartbeat = SCAN_HEARTBEAT.load(Ordering::Relaxed);
    let mut last_imcp_heartbeat = IMCP_HEARTBEAT.load(Ordering::Relaxed);
    let mut scan_progress_at = Instant::now();
    let mut imcp_progress_at = Instant::now();
    loop {
        let scan = RESULT.try_lock().ok().map(|result| *result);
        if let Some(scan) = scan
            && scan.cycle() != last_cycle
        {
            last_cycle = scan.cycle();
            debouncer.update(scan.keys(), |row_index, column_index, pressed| {
                info!(
                    "r:{} c{} {}",
                    row_index,
                    column_index,
                    if pressed { "pressed" } else { "released" }
                );
                enqueue_control_event(&sender2, row_index, column_index, pressed);
            });
        }

        let now = Instant::now();
        let scan_heartbeat = SCAN_HEARTBEAT.load(Ordering::Relaxed);
        if scan_heartbeat != last_scan_heartbeat {
            last_scan_heartbeat = scan_heartbeat;
            scan_progress_at = now;
        }
        let imcp_heartbeat = IMCP_HEARTBEAT.load(Ordering::Relaxed);
        if imcp_heartbeat != last_imcp_heartbeat {
            last_imcp_heartbeat = imcp_heartbeat;
            imcp_progress_at = now;
        }
        let scan_alive = now.saturating_duration_since(scan_progress_at) <= TASK_HEARTBEAT_TIMEOUT;
        let imcp_alive = now.saturating_duration_since(imcp_progress_at) <= TASK_HEARTBEAT_TIMEOUT;
        if scan_alive && imcp_alive {
            watchdog.feed(WATCHDOG_TIMEOUT);
        }
        Timer::after_millis(5).await;
    }
}

type UsbDriverType = UsbDriver<'static, USB>;
type UsbDeviceType = UsbDevice<'static, UsbDriverType>;
type FrameSender =
    embassy_sync::channel::Sender<'static, CriticalSectionRawMutex, Frame, FRAME_CHANNEL_CAPACITY>;
type ImcpClientType = ImcpClient<
    'static,
    'static,
    PriorityReceiver,
    EmbassySender<'static, CriticalSectionRawMutex, PROTOCOL_CHANNEL_CAPACITY>,
>;
type ImcpWriteResult = Result<imcp::EncodedFrame, ImcpError<Infallible, Infallible>>;

// The encoded frame is bounded by MAX_ENCODED_FRAME_SIZE; this enum stays on
// the imcp_task stack only between select and write handling.
#[allow(clippy::large_enum_variant)]
enum WaitOutcome {
    Read(ReadEvent),
    Write(ImcpWriteResult),
    RetryDue,
}

fn earliest_deadline(first: Option<Instant>, second: Option<Instant>) -> Option<Instant> {
    match (first, second) {
        (Some(a), Some(b)) => Some(if a <= b { a } else { b }),
        (Some(a), None) => Some(a),
        (None, other) => other,
    }
}

struct PriorityReceiver {
    protocol: EmbassyReceiver<'static, CriticalSectionRawMutex, PROTOCOL_CHANNEL_CAPACITY>,
    application: embassy_sync::channel::Receiver<
        'static,
        CriticalSectionRawMutex,
        Frame,
        FRAME_CHANNEL_CAPACITY,
    >,
}

impl ImcpReceiver for PriorityReceiver {
    type Error = Infallible;

    async fn receive(&mut self) -> Result<Frame, Self::Error> {
        if let Some(frame) = self.try_receive_urgent()? {
            return Ok(frame);
        }
        Ok(
            match select(
                ImcpReceiver::receive(&mut self.protocol),
                self.application.receive(),
            )
            .await
            {
                embassy_futures::select::Either::First(Ok(frame)) => frame,
                embassy_futures::select::Either::First(Err(never)) => match never {},
                embassy_futures::select::Either::Second(frame) => frame,
            },
        )
    }

    fn try_receive_urgent(&mut self) -> Result<Option<Frame>, Self::Error> {
        Ok(imcp::channel::SyncReceiver::receive(&mut self.protocol).ok())
    }
}

#[embassy_executor::task]
async fn usb_task(mut usb: UsbDeviceType) -> ! {
    usb.run().await
}

#[embassy_executor::task]
async fn scan_matrix(inputs: [Input<'static>; 5], mut outputs: [Output<'static>; 8]) {
    loop {
        bump_heartbeat(&SCAN_HEARTBEAT);
        let mut keys = [[false; MATRIX_COLUMNS]; MATRIX_ROWS];
        for (row_index, output) in outputs.iter_mut().enumerate() {
            output.set_high();

            Timer::after_millis(1).await;

            for (column_index, input) in inputs.iter().enumerate() {
                keys[row_index][column_index] = bool::from(input.level());
            }

            output.set_low();
            Timer::after_millis(1).await;
        }

        if let Ok(mut result) = RESULT.try_lock() {
            result.replace(keys);
        }
    }
}
#[embassy_executor::task]
async fn imcp_task(
    mut imcp: ImcpClientType,
    mut imcp_transport: ImcpTransport,
    device_identity: DeviceIdentity,
) {
    let read_buffer = READ_BUFFER_CELL.init([0u8; TRANSPORT_RX_CHUNK_SIZE]);
    let pending_read = PENDING_READ_CELL.init(PendingRead::<TRANSPORT_RX_CHUNK_SIZE>::new());
    let mut deferred_hello: Option<Frame> = None;
    let tx_sender = FRAME_CHANNEL.sender();
    let protocol_sender = PROTOCOL_CHANNEL.sender();
    let mut retry_deadline: Option<Instant> = None;
    let mut write_backoff_deadline: Option<Instant> = None;
    let mut read_backoff_deadline: Option<Instant> = None;
    let mut heartbeat_deadline = Instant::now()
        .checked_add(TASK_HEARTBEAT_INTERVAL)
        .unwrap_or(Instant::MAX);
    let mut force_write = false;

    reset_device_runtime_state().await;
    imcp.restart_client(device_identity.join_id)
        .await
        .unwrap_or_else(|e| warn!("client restart error {:?}", e));

    loop {
        bump_heartbeat(&IMCP_HEARTBEAT);
        if let Some(frame) = deferred_hello.as_ref()
            && tx_sender.try_send(frame.clone()).is_ok()
        {
            deferred_hello = None;
        }

        // Do not ask the transport for another read until the previous read
        // has been handed to the parser. In particular, a full response queue
        // must not cause the freshly received bytes (possibly an ACK) to be
        // discarded before read_tick sees them.
        if pending_read.is_pending() && protocol_sender.free_capacity() != 0 {
            if process_received_frames(
                &mut imcp,
                &tx_sender,
                &protocol_sender,
                &mut deferred_hello,
                pending_read.bytes(),
                device_identity.device_id,
            )
            .await
            {
                force_write = true;
            }
            pending_read.clear();
            continue;
        }

        if imcp.has_complete_frame() && protocol_sender.free_capacity() != 0 {
            if process_received_frames(
                &mut imcp,
                &tx_sender,
                &protocol_sender,
                &mut deferred_hello,
                &[],
                device_identity.device_id,
            )
            .await
            {
                force_write = true;
            }
            continue;
        }

        let now = Instant::now();
        if now >= heartbeat_deadline {
            heartbeat_deadline = now
                .checked_add(TASK_HEARTBEAT_INTERVAL)
                .unwrap_or(Instant::MAX);
        }
        let read_backoff_active = match read_backoff_deadline {
            Some(deadline) if now < deadline => true,
            Some(_) => {
                read_backoff_deadline = None;
                false
            }
            None => false,
        };
        let write_backoff_active = match write_backoff_deadline {
            Some(deadline) if now < deadline => true,
            Some(_) => {
                write_backoff_deadline = None;
                false
            }
            None => false,
        };
        let read_allowed = !read_backoff_active;
        let pending_before = imcp.pending_response_count() != 0;
        let retry_due = retry_deadline.is_none_or(|deadline| now >= deadline);
        let urgent_waiting = protocol_sender.free_capacity() < PROTOCOL_CHANNEL_CAPACITY;
        let can_write = if write_backoff_active {
            false
        } else if pending_before {
            force_write || urgent_waiting || retry_due
        } else {
            retry_deadline = None;
            true
        };

        let mut next_wakeup = Some(heartbeat_deadline);
        if !read_allowed {
            next_wakeup = earliest_deadline(next_wakeup, read_backoff_deadline);
        }
        if !can_write {
            next_wakeup = earliest_deadline(
                next_wakeup,
                retry_deadline.filter(|deadline| *deadline > now),
            );
            next_wakeup = earliest_deadline(next_wakeup, write_backoff_deadline);
        }

        let read = async {
            if pending_read.is_pending() || !read_allowed {
                core::future::pending::<ReadEvent>().await
            } else {
                imcp_transport.read(&mut read_buffer[..]).await
            }
        };
        let write = async {
            if can_write {
                imcp.write_tick().await
            } else {
                core::future::pending::<ImcpWriteResult>().await
            }
        };
        let timer = async {
            if let Some(deadline) = next_wakeup {
                Timer::at(deadline).await;
            } else {
                core::future::pending::<()>().await;
            }
        };

        let outcome = match select3(read, write, timer).await {
            Either3::First(event) => WaitOutcome::Read(event),
            Either3::Second(result) => WaitOutcome::Write(result),
            Either3::Third(()) => WaitOutcome::RetryDue,
        };

        match outcome {
            WaitOutcome::Read(ReadEvent::Data(s)) => {
                debug!("imcp rx {} bytes: {:?}", s, &read_buffer[..s]);
                if protocol_sender.free_capacity() == 0 {
                    if !pending_read.store(&read_buffer[..s]) {
                        warn!("failed stage transport read");
                    }
                } else if process_received_frames(
                    &mut imcp,
                    &tx_sender,
                    &protocol_sender,
                    &mut deferred_hello,
                    &read_buffer[..s],
                    device_identity.device_id,
                )
                .await
                {
                    force_write = true;
                }
            }
            WaitOutcome::Read(ReadEvent::UsbConnected) => {
                info!("usb cdc connected; switching IMCP transport");
                pending_read.clear();
                deferred_hello = None;
                retry_deadline = None;
                write_backoff_deadline = None;
                read_backoff_deadline = None;
                force_write = false;
                reset_device_runtime_state().await;
                imcp.restart_client(device_identity.join_id)
                    .await
                    .unwrap_or_else(|e| warn!("usb restart error {:?}", e));
            }
            WaitOutcome::Read(ReadEvent::UsbDisconnected) => {
                info!("usb cdc disconnected; falling back to UART");
                pending_read.clear();
                deferred_hello = None;
                retry_deadline = None;
                write_backoff_deadline = None;
                read_backoff_deadline = None;
                force_write = false;
                reset_device_runtime_state().await;
                imcp.restart_client(device_identity.join_id)
                    .await
                    .unwrap_or_else(|e| warn!("UART restart error {:?}", e));
            }
            WaitOutcome::Read(ReadEvent::UartError) => {
                // transport.rs already logged the read error; back off instead
                // of spinning and flooding logs while UART stays unavailable.
                read_backoff_deadline = Instant::now().checked_add(CLIENT_RETRY_INTERVAL);
            }
            WaitOutcome::Read(ReadEvent::UsbIgnoredWhileFaulted) => {
                // Faulted USB reads can complete on every poll; keep them paced.
                read_backoff_deadline = Instant::now().checked_add(CLIENT_RETRY_INTERVAL);
            }
            WaitOutcome::Write(Ok(encoded)) => match imcp_transport.write_frame(&encoded).await {
                WriteEvent::Sent => {
                    info!("write {:?}", encoded);
                    write_backoff_deadline = None;
                    let now = Instant::now();
                    let pending_after = imcp.pending_response_count() != 0;
                    if !pending_after {
                        retry_deadline = None;
                    } else if !pending_before
                        || !force_write
                        || retry_due
                        || retry_deadline.is_none()
                    {
                        retry_deadline = now.checked_add(CLIENT_RETRY_INTERVAL);
                    }
                    force_write = false;
                }
                WriteEvent::UsbDisconnected => {
                    info!("usb cdc disconnected during write; falling back to UART");
                    pending_read.clear();
                    deferred_hello = None;
                    retry_deadline = None;
                    write_backoff_deadline = None;
                    read_backoff_deadline = None;
                    force_write = false;
                    reset_device_runtime_state().await;
                    imcp.restart_client(device_identity.join_id)
                        .await
                        .unwrap_or_else(|e| warn!("UART restart error {:?}", e));
                }
                WriteEvent::UartError => {
                    // transport.rs already logged the UART write failure.
                    force_write = false;
                    write_backoff_deadline = Instant::now().checked_add(CLIENT_RETRY_INTERVAL);
                }
            },
            WaitOutcome::Write(Err(ImcpError::ProtocolError(
                ProtocolError::PendingFrameExhausted,
            ))) => {
                warn!("pending frame exhausted; dropping unacknowledged frame");
                let _ = imcp.abandon_pending_set();
                retry_deadline = None;
                write_backoff_deadline = None;
                force_write = false;
            }
            WaitOutcome::Write(Err(error)) => {
                warn!("write error {:?}", error);
                force_write = false;
                write_backoff_deadline = Instant::now().checked_add(CLIENT_RETRY_INTERVAL);
            }
            WaitOutcome::RetryDue => {}
        }
    }
}

async fn process_received_frames(
    imcp: &mut ImcpClientType,
    sender: &FrameSender,
    protocol_sender: &embassy_sync::channel::Sender<
        'static,
        CriticalSectionRawMutex,
        Frame,
        PROTOCOL_CHANNEL_CAPACITY,
    >,
    deferred_hello: &mut Option<Frame>,
    mut new_data: &[u8],
    device_id: u64,
) -> bool {
    let mut needs_response = false;
    loop {
        if protocol_sender.free_capacity() == 0 {
            return needs_response;
        }

        let frame = match imcp.read_tick(new_data).await {
            Ok(frame) => frame,
            Err(error) => {
                warn!("failed parse frame {:?}, bytes: {:?}", error, new_data);
                return needs_response;
            }
        };
        new_data = &[];

        if let Some(frame) = frame {
            if matches!(
                frame.payload(),
                FramePayload::Ping
                    | FramePayload::Set(_)
                    | FramePayload::SetAddress { .. }
                    | FramePayload::ReleaseAddress(_)
            ) {
                needs_response = true;
            }
            handle_incoming_frame(sender, deferred_hello, &frame, device_id);
        }

        if !imcp.has_complete_frame() {
            return needs_response;
        }
    }
}

async fn reset_device_runtime_state() {
    let mut state = DEVICE_STATE.lock().await;
    *state = DeviceRuntimeState::new();
    FRAME_CHANNEL.clear();
    PROTOCOL_CHANNEL.clear();
}

fn enqueue_control_event(sender: &FrameSender, row: u8, column: u8, pressed: bool) {
    if !can_enqueue_control_event(sender.free_capacity()) {
        warn!("dropping control event to preserve protocol response capacity");
        return;
    }

    let frame = if let Ok(mut state) = DEVICE_STATE.try_lock() {
        let Some(address) = state.address() else {
            return;
        };
        let columns = u8::try_from(MATRIX_COLUMNS).unwrap_or(u8::MAX);
        let Some(control_id) = control_id_from_matrix_position(row, column, columns) else {
            warn!(
                "matrix position out of range row={} column={} columns={}",
                row, column, columns
            );
            return;
        };
        match build_button_control_event(&mut state, control_id, pressed)
            .and_then(|packet| encode_set_frame(address, &packet))
        {
            Ok(frame) => Some(frame),
            Err(e) => {
                warn!("failed build control event {:?}", e);
                None
            }
        }
    } else {
        None
    };

    if let Some(frame) = frame
        && let Err(e) = sender.try_send(frame)
    {
        warn!("failed queue control event {:?}", e);
    }
}

fn device_descriptor() -> DeviceDescriptor {
    DeviceDescriptor {
        device_id: 0,
        device_kind: DeviceKind::UpperPanelDdi,
        firmware_version: Version {
            major: 0,
            minor: 1,
            patch: 0,
        },
        capabilities: Capabilities {
            displays: 0,
            controls: u16::try_from(MATRIX_ROWS.saturating_mul(MATRIX_COLUMNS)).unwrap_or(u16::MAX),
            features: FEATURE_CONTROL_EVENTS,
        },
    }
}

fn handle_incoming_frame(
    sender: &FrameSender,
    deferred_hello: &mut Option<Frame>,
    frame: &Frame,
    device_id: u64,
) {
    let (assigned_address, released_address, effect, hello_address) =
        if let Ok(mut state) = DEVICE_STATE.try_lock() {
            let assigned_address = try_assign_address_from_frame(&mut state, frame);
            let released_address = try_release_address_from_frame(&mut state, frame);
            let effect = apply_master_application_frame(&mut state, frame);
            let hello_address = if effect.queue_device_hello {
                state.address()
            } else {
                None
            };
            (assigned_address, released_address, effect, hello_address)
        } else {
            (None, None, MasterApplicationEffect::none(), None)
        };

    if let Some(address) = released_address {
        *deferred_hello = None;
        FRAME_CHANNEL.clear();
        info!("released IMCP address {}", address);
    }
    if let Some(address) = assigned_address {
        enqueue_device_hello(sender, deferred_hello, address, device_id);
    }
    if let Some(address) = hello_address {
        enqueue_device_hello(sender, deferred_hello, address, device_id);
    }
    if let Some(applied) = effect.display {
        if applied.accepted {
            debug!("accepted display update seq={}", applied.data.seq);
        } else {
            debug!("ignored stale display update seq={}", applied.data.seq);
        }
    }
}

fn enqueue_device_hello(
    sender: &FrameSender,
    deferred_hello: &mut Option<Frame>,
    address: u8,
    device_id: u64,
) {
    let hello = build_device_hello_packet(DeviceDescriptor {
        device_id,
        ..device_descriptor()
    });
    match encode_set_frame(address, &hello) {
        Ok(frame) => {
            if sender.try_send(frame.clone()).is_err() {
                // Repeated requests have the same descriptor and address, so
                // one deferred response is sufficient while the queue drains.
                *deferred_hello = Some(frame);
            }
        }
        Err(e) => warn!("failed encode device hello {:?}", e),
    }
}

#[cfg(feature = "rp2040")]
fn initialize_device_identity(flash: Peri<'static, FLASH>) -> DeviceIdentity {
    let device_id = read_rp2040_device_id(flash);
    let join_id = generate_rp2040_join_id();
    DeviceIdentity { device_id, join_id }
}

#[cfg(feature = "rp235x")]
fn initialize_device_identity(
    _flash: Peri<'static, FLASH>,
    trng: Peri<'static, TRNG>,
) -> DeviceIdentity {
    let device_id = read_rp235x_device_id();
    let join_id = generate_rp235x_join_id(trng);
    DeviceIdentity { device_id, join_id }
}

#[cfg(feature = "rp2040")]
fn read_rp2040_device_id(flash: Peri<'static, FLASH>) -> u64 {
    let mut flash = Flash::<Blocking, FLASH_SIZE>::new_blocking(flash);
    let mut unique_id = [0u8; 8];
    match flash.blocking_unique_id(&mut unique_id) {
        Ok(()) => u64::from_be_bytes(unique_id),
        Err(error) => {
            warn!("failed read flash unique id {:?}", error);
            0
        }
    }
}

#[cfg(feature = "rp235x")]
fn read_rp235x_device_id() -> u64 {
    match otp::get_chipid() {
        Ok(chip_id) => chip_id,
        Err(error) => {
            warn!("failed read chip id {:?}", error);
            0
        }
    }
}

#[cfg(feature = "rp2040")]
fn generate_rp2040_join_id() -> u32 {
    let mut rng = RoscRng;
    rng.next_u32()
}

#[cfg(feature = "rp235x")]
fn generate_rp235x_join_id(trng: Peri<'static, TRNG>) -> u32 {
    let mut trng = Trng::new_blocking(trng, TrngConfig::default());
    trng.blocking_next_u32()
}
