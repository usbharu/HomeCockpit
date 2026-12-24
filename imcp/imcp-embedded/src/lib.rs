#![cfg_attr(not(test), no_std)]

use core::{error::Error, fmt::Display};

#[cfg(feature = "embassy-rp")]
use embassy_time::Instant;
use embassy_time::{Duration, Timer, with_timeout};
use embedded_hal::digital::OutputPin;
use embedded_io_async::{ErrorType, Read, Write};

#[cfg(feature = "embassy-rp")]
use embassy_rp::{pac::uart::Uart as RpUartRegs, uart::BufferedUart};
#[cfg(feature = "embassy-rp")]
use embedded_io_async::{BufRead, ReadReady};

/// Largest accepted baud rate. Higher rates would leave no whole-microsecond
/// byte time and make idle timing meaningless.
pub const MAX_BAUD_RATE: u32 = 10_000_000;
/// Maximum encoded IMCP frame size (`MAX_ENCODED_FRAME_SIZE` in imcp).
const MAX_ENCODED_FRAME_BYTES: u64 = 278;
const BUS_IDLE_TIMEOUT_PERIODS: u64 = 64;
const MIN_BUS_IDLE_TIMEOUT_US: u64 = 1_000;
const MAX_BUS_IDLE_TIMEOUT_US: u64 = 10_000_000;
// Covers the 320-byte BufferedUart software TX buffer used by upper_panel_ddi
// plus the 32-byte PL011 TX FIFO (352 bytes), with margin for the maximum
// encoded IMCP frame.
const TX_COMPLETION_BYTE_TIMES: u64 = MAX_ENCODED_FRAME_BYTES + 128;
const MIN_TX_COMPLETION_TIMEOUT_US: u64 = 10_000;
const MIN_TX_POLL_INTERVAL_US: u64 = 10;
const MAX_TX_POLL_INTERVAL_US: u64 = 1_000;

/// Error for carrier-sense and TX-completion waits. `Timeout` is explicit so
/// a stuck bus or unread RX stream cannot block the caller forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusWaitError<E> {
    Uart(E),
    Timeout,
}

#[allow(async_fn_in_trait)]
pub trait CarrierSenseUart: Read + Write {
    async fn wait_bus_idle(
        &mut self,
        idle_for_us: u64,
        sample_interval_us: u64,
        timeout_us: u64,
    ) -> Result<(), BusWaitError<Self::Error>>;

    /// Wait until the UART reports the last queued byte has left the
    /// transmitter. The default falls back to flushing the embedded-io writer
    /// under a finite timeout.
    async fn wait_tx_complete(
        &mut self,
        timeout_us: u64,
        _poll_interval_us: u64,
    ) -> Result<(), BusWaitError<Self::Error>> {
        with_timeout(Duration::from_micros(timeout_us), Write::flush(self))
            .await
            .map_err(|_| BusWaitError::Timeout)?
            .map_err(BusWaitError::Uart)
    }
}

pub struct ImcpEmbedded<U, D>
where
    U: CarrierSenseUart,
    D: OutputPin,
{
    uart: U,
    de_pin: Option<D>,
    byte_time_micro: u64,
    idle_for_micro: u64,
    tx_finish_margin_micro: u64,
    bus_idle_timeout_micro: u64,
    tx_completion_timeout_micro: u64,
    write_timeout_micro: u64,
    tx_poll_interval_micro: u64,
}

struct DeGuard<'a, D: OutputPin> {
    pin: &'a mut D,
    active: bool,
}

impl<'a, D: OutputPin> DeGuard<'a, D> {
    fn new(pin: &'a mut D) -> Self {
        Self { pin, active: false }
    }

    fn set_high(&mut self) -> Result<(), D::Error> {
        // Mark active before the call so a failed high transition still
        // attempts to return the transceiver to receive mode on drop.
        self.active = true;
        self.pin.set_high()
    }

    fn release(&mut self) -> Result<(), D::Error> {
        if self.active {
            self.pin.set_low()?;
            self.active = false;
        }
        Ok(())
    }
}

impl<D: OutputPin> Drop for DeGuard<'_, D> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.pin.set_low();
        }
    }
}

impl<U, D> ImcpEmbedded<U, D>
where
    U: CarrierSenseUart,
    D: OutputPin,
{
    pub fn new(
        uart: U,
        mut de_pin: Option<D>,
        baud_rate: u32,
    ) -> Result<Self, ImcpEmbeddedError<U::Error, D::Error>> {
        if baud_rate == 0 || baud_rate > MAX_BAUD_RATE {
            return Err(ImcpEmbeddedError::InvalidBaudRate);
        }

        let byte_time_us: u64 = (1_000_000u64 * 10).div_ceil(u64::from(baud_rate)).max(1);
        // マージンも設定 (例: 1バイト分)
        let tx_finish_margin_us = byte_time_us;
        let idle_for_us = byte_time_us + (byte_time_us / 2);
        let encoded_frame_time_us = byte_time_us.saturating_mul(MAX_ENCODED_FRAME_BYTES);
        let bus_idle_timeout_us = encoded_frame_time_us
            .saturating_mul(2)
            .max(idle_for_us.saturating_mul(BUS_IDLE_TIMEOUT_PERIODS))
            .clamp(MIN_BUS_IDLE_TIMEOUT_US, MAX_BUS_IDLE_TIMEOUT_US);
        let tx_completion_timeout_us = byte_time_us
            .saturating_mul(TX_COMPLETION_BYTE_TIMES)
            .max(MIN_TX_COMPLETION_TIMEOUT_US);
        let write_timeout_us = encoded_frame_time_us
            .saturating_add(tx_completion_timeout_us)
            .max(tx_completion_timeout_us);
        let tx_poll_interval_us =
            (byte_time_us / 4).clamp(MIN_TX_POLL_INTERVAL_US, MAX_TX_POLL_INTERVAL_US);

        // 初期状態を受信モードに設定
        if let Some(ref mut pin) = de_pin {
            pin.set_low().map_err(ImcpEmbeddedError::Pin)?;
        }

        Ok(Self {
            uart,
            de_pin,
            byte_time_micro: byte_time_us,
            idle_for_micro: idle_for_us,
            tx_finish_margin_micro: tx_finish_margin_us,
            bus_idle_timeout_micro: bus_idle_timeout_us,
            tx_completion_timeout_micro: tx_completion_timeout_us,
            write_timeout_micro: write_timeout_us,
            tx_poll_interval_micro: tx_poll_interval_us,
        })
    }
}

impl<U, D> Read for ImcpEmbedded<U, D>
where
    U: CarrierSenseUart,
    D: OutputPin,
{
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        Read::read(&mut self.uart, buf)
            .await
            .map_err(ImcpEmbeddedError::Uart)
    }
}

impl<U, D> Write for ImcpEmbedded<U, D>
where
    U: CarrierSenseUart,
    D: OutputPin,
{
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        if buf.is_empty() {
            return Ok(0);
        }

        self.uart
            .wait_bus_idle(
                self.idle_for_micro,
                (self.byte_time_micro / 8).max(1),
                self.bus_idle_timeout_micro,
            )
            .await
            .map_err(|error| match error {
                BusWaitError::Uart(error) => ImcpEmbeddedError::Uart(error),
                BusWaitError::Timeout => ImcpEmbeddedError::BusIdleTimeout,
            })?;

        // 2. 送信モードに設定 (DE=HIGH). The guard restores DE=LOW on every
        // return path when this write future is cancelled or times out.
        let mut de_guard = self.de_pin.as_mut().map(DeGuard::new);
        if let Some(guard) = de_guard.as_mut() {
            guard.set_high().map_err(ImcpEmbeddedError::Pin)?;
        }

        // 3. 内部の UART を使ってデータを送信
        let write_result = with_timeout(
            Duration::from_micros(self.write_timeout_micro),
            Write::write_all(&mut self.uart, buf),
        )
        .await;
        let write_result: Result<(), BusWaitError<U::Error>> = match write_result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(BusWaitError::Uart(error)),
            Err(_) => Err(BusWaitError::Timeout),
        };
        let tx_result: Result<(), BusWaitError<U::Error>> = if write_result.is_ok() {
            self.uart
                .wait_tx_complete(
                    self.tx_completion_timeout_micro,
                    self.tx_poll_interval_micro,
                )
                .await
        } else {
            Ok(())
        };

        // 4. Keep DE asserted for the final byte shift-register margin even
        // when the UART reports its TX buffer empty.
        if write_result.is_ok() && tx_result.is_ok() {
            Timer::after(Duration::from_micros(self.tx_finish_margin_micro)).await;
        }

        // 5. 受信モードに戻す (DE=LOW)
        let release_result = match de_guard.as_mut() {
            Some(guard) => guard.release().map_err(ImcpEmbeddedError::Pin),
            None => Ok(()),
        };

        write_result.map_err(|error| match error {
            BusWaitError::Uart(error) => ImcpEmbeddedError::Uart(error),
            BusWaitError::Timeout => ImcpEmbeddedError::TxTimeout,
        })?;
        tx_result.map_err(|error| match error {
            BusWaitError::Uart(error) => ImcpEmbeddedError::Uart(error),
            BusWaitError::Timeout => ImcpEmbeddedError::TxTimeout,
        })?;
        release_result?;

        Ok(buf.len())
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        with_timeout(
            Duration::from_micros(self.tx_completion_timeout_micro),
            Write::flush(&mut self.uart),
        )
        .await
        .map_err(|_| ImcpEmbeddedError::TxTimeout)?
        .map_err(ImcpEmbeddedError::Uart)
    }
}

/// UARTエラーとPinエラーを統合するカスタムエラー型
#[derive(Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum ImcpEmbeddedError<UE, PE>
where
    UE: core::fmt::Debug, // エラーはデバッグ表示できる必要がある
    PE: core::fmt::Debug,
{
    /// 内部のUART (Read/Write) からのエラー
    Uart(UE),
    /// DE/REピン (OutputPin) からのエラー
    Pin(PE),
    /// baud_rate が 0 または対応上限を超えている
    InvalidBaudRate,
    /// バスが有限タイムアウト内に idle にならなかった
    BusIdleTimeout,
    /// UART の送信完了待ちが有限タイムアウト内に終わらなかった
    TxTimeout,
}

impl<UE, PE> Error for ImcpEmbeddedError<UE, PE>
where
    UE: core::fmt::Debug, // エラーはデバッグ表示できる必要がある
    PE: core::fmt::Debug,
{
}

impl<UE, PE> Display for ImcpEmbeddedError<UE, PE>
where
    UE: core::fmt::Debug, // エラーはデバッグ表示できる必要がある
    PE: core::fmt::Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ImcpEmbeddedError::Uart(ue) => write!(f, "UART Error {:?}", ue),
            ImcpEmbeddedError::Pin(pe) => write!(f, "Pin Error {:?}", pe),
            ImcpEmbeddedError::InvalidBaudRate => write!(f, "Invalid baud rate"),
            ImcpEmbeddedError::BusIdleTimeout => write!(f, "Bus idle timeout"),
            ImcpEmbeddedError::TxTimeout => write!(f, "UART TX completion timeout"),
        }
    }
}

/// embedded-io-async の Error トレイトを実装
impl<UE, PE> embedded_io_async::Error for ImcpEmbeddedError<UE, PE>
where
    UE: core::fmt::Debug, // エラーはデバッグ表示できる必要がある
    PE: core::fmt::Debug,
{
    fn kind(&self) -> embedded_io_async::ErrorKind {
        // 必要に応じて、UE の kind() を返す実装も可能
        embedded_io_async::ErrorKind::Other
    }
}

/// ErrorType トレイトの実装
impl<U, P> ErrorType for ImcpEmbedded<U, P>
where
    U: CarrierSenseUart,
    P: OutputPin,
{
    type Error = ImcpEmbeddedError<U::Error, P::Error>;
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use core::cell::RefCell;
    use std::rc::Rc;
    use std::vec::Vec;

    use embedded_io_async::{ErrorType, Read, Write};
    use futures::executor::block_on;

    use super::{
        BusWaitError, CarrierSenseUart, DeGuard, ImcpEmbedded, ImcpEmbeddedError, MAX_BAUD_RATE,
    };

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum FakeUartError {
        WriteFailed,
    }

    impl core::fmt::Display for FakeUartError {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            match self {
                FakeUartError::WriteFailed => write!(f, "fake UART write failed"),
            }
        }
    }

    impl core::error::Error for FakeUartError {}

    impl embedded_io_async::Error for FakeUartError {
        fn kind(&self) -> embedded_io_async::ErrorKind {
            embedded_io_async::ErrorKind::Other
        }
    }

    #[derive(Default)]
    struct FakeUartState {
        written: Vec<u8>,
        bus_timeout: bool,
        tx_timeout: bool,
        tx_uart_error: bool,
        fail_write: bool,
        pending_write: bool,
        pending_flush: bool,
        wait_bus_idle_calls: usize,
        wait_tx_complete_calls: usize,
    }

    struct FakeUart {
        state: Rc<RefCell<FakeUartState>>,
    }

    impl FakeUart {
        fn new(state: Rc<RefCell<FakeUartState>>) -> Self {
            Self { state }
        }
    }

    impl ErrorType for FakeUart {
        type Error = FakeUartError;
    }

    impl Read for FakeUart {
        async fn read(&mut self, _buf: &mut [u8]) -> Result<usize, Self::Error> {
            Ok(0)
        }
    }

    impl Write for FakeUart {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            if self.state.borrow().pending_write {
                return core::future::pending::<Result<usize, Self::Error>>().await;
            }
            let mut state = self.state.borrow_mut();
            if state.fail_write {
                return Err(FakeUartError::WriteFailed);
            }
            state.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        async fn flush(&mut self) -> Result<(), Self::Error> {
            if self.state.borrow().pending_flush {
                return core::future::pending::<Result<(), Self::Error>>().await;
            }
            Ok(())
        }
    }

    impl CarrierSenseUart for FakeUart {
        async fn wait_bus_idle(
            &mut self,
            _idle_for_us: u64,
            _sample_interval_us: u64,
            _timeout_us: u64,
        ) -> Result<(), BusWaitError<Self::Error>> {
            let mut state = self.state.borrow_mut();
            state.wait_bus_idle_calls += 1;
            if state.bus_timeout {
                Err(BusWaitError::Timeout)
            } else {
                Ok(())
            }
        }

        async fn wait_tx_complete(
            &mut self,
            _timeout_us: u64,
            _poll_interval_us: u64,
        ) -> Result<(), BusWaitError<Self::Error>> {
            let mut state = self.state.borrow_mut();
            state.wait_tx_complete_calls += 1;
            if state.tx_timeout {
                Err(BusWaitError::Timeout)
            } else if state.tx_uart_error {
                Err(BusWaitError::Uart(FakeUartError::WriteFailed))
            } else {
                Ok(())
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum FakePinError {
        LowFailed,
    }

    impl embedded_hal::digital::Error for FakePinError {
        fn kind(&self) -> embedded_hal::digital::ErrorKind {
            embedded_hal::digital::ErrorKind::Other
        }
    }

    #[derive(Default)]
    struct FakePinState {
        transitions: Vec<bool>,
        fail_low: bool,
    }

    struct FakePin {
        state: Rc<RefCell<FakePinState>>,
    }

    impl FakePin {
        fn new(state: Rc<RefCell<FakePinState>>) -> Self {
            Self { state }
        }
    }

    impl embedded_hal::digital::ErrorType for FakePin {
        type Error = FakePinError;
    }

    impl embedded_hal::digital::OutputPin for FakePin {
        fn set_low(&mut self) -> Result<(), Self::Error> {
            let mut state = self.state.borrow_mut();
            if state.fail_low {
                return Err(FakePinError::LowFailed);
            }
            state.transitions.push(false);
            Ok(())
        }

        fn set_high(&mut self) -> Result<(), Self::Error> {
            self.state.borrow_mut().transitions.push(true);
            Ok(())
        }
    }

    fn new_embedded(
        uart_state: Rc<RefCell<FakeUartState>>,
        pin_state: Rc<RefCell<FakePinState>>,
        baud_rate: u32,
    ) -> Result<ImcpEmbedded<FakeUart, FakePin>, ImcpEmbeddedError<FakeUartError, FakePinError>>
    {
        ImcpEmbedded::new(
            FakeUart::new(uart_state),
            Some(FakePin::new(pin_state)),
            baud_rate,
        )
    }

    #[test]
    fn uart_error_reports_the_embedded_io_error_kind() {
        let error = ImcpEmbeddedError::<&str, &str>::Uart("uart");

        assert_eq!(
            embedded_io_async::Error::kind(&error),
            embedded_io_async::ErrorKind::Other
        );
    }

    #[test]
    fn new_rejects_zero_and_excessive_baud_rates() {
        for baud_rate in [0, MAX_BAUD_RATE + 1] {
            let uart_state = Rc::new(RefCell::new(FakeUartState::default()));
            let pin_state = Rc::new(RefCell::new(FakePinState::default()));
            let result = new_embedded(Rc::clone(&uart_state), Rc::clone(&pin_state), baud_rate);
            assert!(matches!(result, Err(ImcpEmbeddedError::InvalidBaudRate)));
            assert!(pin_state.borrow().transitions.is_empty());
        }
    }

    #[test]
    fn write_waits_for_bus_writes_data_and_releases_de() {
        block_on(async {
            let uart_state = Rc::new(RefCell::new(FakeUartState::default()));
            let pin_state = Rc::new(RefCell::new(FakePinState::default()));
            let mut embedded = new_embedded(Rc::clone(&uart_state), Rc::clone(&pin_state), 115_200)
                .expect("valid baud rate");
            assert_eq!(pin_state.borrow().transitions, [false]);

            let written = embedded.write(b"hello").await.expect("write succeeds");

            assert_eq!(written, 5);
            assert_eq!(uart_state.borrow().written, b"hello");
            assert_eq!(uart_state.borrow().wait_bus_idle_calls, 1);
            assert_eq!(uart_state.borrow().wait_tx_complete_calls, 1);
            assert_eq!(pin_state.borrow().transitions, [false, true, false]);
        });
    }

    #[test]
    fn write_reports_bus_idle_timeout_without_asserting_de() {
        block_on(async {
            let uart_state = Rc::new(RefCell::new(FakeUartState::default()));
            uart_state.borrow_mut().bus_timeout = true;
            let pin_state = Rc::new(RefCell::new(FakePinState::default()));
            let mut embedded = new_embedded(Rc::clone(&uart_state), Rc::clone(&pin_state), 115_200)
                .expect("valid baud rate");

            let result = embedded.write(b"x").await;

            assert!(matches!(result, Err(ImcpEmbeddedError::BusIdleTimeout)));
            assert!(uart_state.borrow().written.is_empty());
            assert_eq!(pin_state.borrow().transitions, [false]);
        });
    }

    #[test]
    fn write_error_releases_de_pin() {
        block_on(async {
            let uart_state = Rc::new(RefCell::new(FakeUartState::default()));
            uart_state.borrow_mut().fail_write = true;
            let pin_state = Rc::new(RefCell::new(FakePinState::default()));
            let mut embedded = new_embedded(Rc::clone(&uart_state), Rc::clone(&pin_state), 115_200)
                .expect("valid baud rate");

            let result = embedded.write(b"x").await;

            assert!(matches!(
                result,
                Err(ImcpEmbeddedError::Uart(FakeUartError::WriteFailed))
            ));
            assert_eq!(pin_state.borrow().transitions, [false, true, false]);
        });
    }

    #[test]
    fn write_tx_timeout_releases_de_pin() {
        block_on(async {
            let uart_state = Rc::new(RefCell::new(FakeUartState::default()));
            uart_state.borrow_mut().tx_timeout = true;
            let pin_state = Rc::new(RefCell::new(FakePinState::default()));
            let mut embedded = new_embedded(Rc::clone(&uart_state), Rc::clone(&pin_state), 115_200)
                .expect("valid baud rate");

            let result = embedded.write(b"x").await;

            assert!(matches!(result, Err(ImcpEmbeddedError::TxTimeout)));
            assert_eq!(uart_state.borrow().written, b"x");
            assert_eq!(pin_state.borrow().transitions, [false, true, false]);
        });
    }

    #[test]
    fn bus_idle_timeout_covers_max_frame_at_115200_and_is_bounded_at_low_baud() {
        let uart_state = Rc::new(RefCell::new(FakeUartState::default()));
        let pin_state = Rc::new(RefCell::new(FakePinState::default()));
        let embedded = new_embedded(Rc::clone(&uart_state), Rc::clone(&pin_state), 115_200)
            .expect("valid baud rate");
        assert!(embedded.bus_idle_timeout_micro >= 48_000);
        assert_eq!(
            embedded.idle_for_micro,
            embedded.byte_time_micro + embedded.byte_time_micro / 2
        );

        let uart_state = Rc::new(RefCell::new(FakeUartState::default()));
        let pin_state = Rc::new(RefCell::new(FakePinState::default()));
        let extreme = new_embedded(Rc::clone(&uart_state), Rc::clone(&pin_state), 1)
            .expect("baud 1 is still a positive rate");
        assert!(extreme.bus_idle_timeout_micro <= super::MAX_BUS_IDLE_TIMEOUT_US);
        assert!(extreme.tx_completion_timeout_micro > 0);
        assert!(extreme.write_timeout_micro >= extreme.tx_completion_timeout_micro);
        assert!(
            (super::MIN_TX_POLL_INTERVAL_US..=super::MAX_TX_POLL_INTERVAL_US)
                .contains(&extreme.tx_poll_interval_micro)
        );
    }

    #[test]
    fn tx_completion_timeout_covers_uart_buffers_at_115200_and_9600() {
        const UART_TX_BYTES: u64 = 320 + 32;
        const TX_COMPLETION_BYTES: u64 = 406;

        for baud_rate in [115_200u32, 9_600] {
            let uart_state = Rc::new(RefCell::new(FakeUartState::default()));
            let pin_state = Rc::new(RefCell::new(FakePinState::default()));
            let embedded = new_embedded(Rc::clone(&uart_state), Rc::clone(&pin_state), baud_rate)
                .expect("valid baud rate");
            let required_us = embedded.byte_time_micro.saturating_mul(UART_TX_BYTES);
            assert!(
                embedded.tx_completion_timeout_micro > required_us,
                "baud {baud_rate} timeout {} should exceed {required_us} us for {UART_TX_BYTES} bytes",
                embedded.tx_completion_timeout_micro
            );
            let budget_us = embedded.byte_time_micro.saturating_mul(TX_COMPLETION_BYTES);
            assert!(
                embedded.tx_completion_timeout_micro >= budget_us,
                "baud {baud_rate} timeout {} should cover the {TX_COMPLETION_BYTES}-byte budget {budget_us} us",
                embedded.tx_completion_timeout_micro
            );

            if baud_rate == 115_200 {
                assert!(embedded.tx_completion_timeout_micro > 30_600);
            }
        }
    }

    #[test]
    fn flush_reports_tx_timeout_when_the_uart_never_flushes() {
        block_on(async {
            let uart_state = Rc::new(RefCell::new(FakeUartState::default()));
            let pin_state = Rc::new(RefCell::new(FakePinState::default()));
            let mut embedded =
                new_embedded(Rc::clone(&uart_state), Rc::clone(&pin_state), MAX_BAUD_RATE)
                    .expect("valid baud rate");
            assert!(embedded.tx_completion_timeout_micro <= 20_000);
            embedded.flush().await.expect("normal flush succeeds");

            uart_state.borrow_mut().pending_flush = true;
            let result = embedded.flush().await;

            assert!(matches!(result, Err(ImcpEmbeddedError::TxTimeout)));
        });
    }

    #[test]
    fn low_baud_tx_completion_timeout_is_linked_to_byte_time() {
        block_on(async {
            let uart_state = Rc::new(RefCell::new(FakeUartState::default()));
            let pin_state = Rc::new(RefCell::new(FakePinState::default()));
            let mut embedded = new_embedded(Rc::clone(&uart_state), Rc::clone(&pin_state), 1_200)
                .expect("valid baud rate");
            assert!(embedded.tx_completion_timeout_micro >= 500_000);
            assert_eq!(embedded.tx_poll_interval_micro, 1_000);
            uart_state.borrow_mut().tx_timeout = true;

            let result = embedded.write(b"x").await;

            assert!(matches!(result, Err(ImcpEmbeddedError::TxTimeout)));
            assert_eq!(uart_state.borrow().wait_tx_complete_calls, 1);
            assert_eq!(pin_state.borrow().transitions, [false, true, false]);
        });
    }

    #[test]
    fn write_all_timeout_releases_de_pin() {
        block_on(async {
            let uart_state = Rc::new(RefCell::new(FakeUartState::default()));
            uart_state.borrow_mut().pending_write = true;
            let pin_state = Rc::new(RefCell::new(FakePinState::default()));
            let mut embedded =
                new_embedded(Rc::clone(&uart_state), Rc::clone(&pin_state), MAX_BAUD_RATE)
                    .expect("valid baud rate");
            assert!(embedded.write_timeout_micro <= 20_000);

            let result = embedded.write(b"x").await;

            assert!(matches!(result, Err(ImcpEmbeddedError::TxTimeout)));
            assert_eq!(pin_state.borrow().transitions, [false, true, false]);
        });
    }

    #[test]
    fn cancelled_write_drops_de_guard_to_low() {
        block_on(async {
            let uart_state = Rc::new(RefCell::new(FakeUartState::default()));
            uart_state.borrow_mut().pending_write = true;
            let pin_state = Rc::new(RefCell::new(FakePinState::default()));
            let mut embedded = new_embedded(Rc::clone(&uart_state), Rc::clone(&pin_state), 115_200)
                .expect("valid baud rate");
            let mut write_future = Box::pin(embedded.write(b"x"));

            let first_poll = core::future::poll_fn(|context| {
                core::task::Poll::Ready(core::future::Future::poll(write_future.as_mut(), context))
            })
            .await;
            assert!(first_poll.is_pending());
            assert_eq!(pin_state.borrow().transitions, [false, true]);

            drop(write_future);
            assert_eq!(pin_state.borrow().transitions, [false, true, false]);
        });
    }

    #[test]
    fn de_guard_restores_receive_mode_on_drop() {
        let pin_state = Rc::new(RefCell::new(FakePinState::default()));
        let mut pin = FakePin::new(Rc::clone(&pin_state));
        {
            let mut guard = DeGuard::new(&mut pin);
            guard.set_high().unwrap();
        }
        assert_eq!(pin_state.borrow().transitions, [true, false]);
    }
}

#[cfg(feature = "embassy-rp")]
pub struct RpUartCarrierSense<'d> {
    uart: BufferedUart<'d>,
    regs: RpUartRegs,
}

#[cfg(feature = "embassy-rp")]
impl<'d> RpUartCarrierSense<'d> {
    pub fn new(uart: BufferedUart<'d>, regs: RpUartRegs) -> Self {
        Self { uart, regs }
    }
}

#[cfg(feature = "embassy-rp")]
impl<'d> ErrorType for RpUartCarrierSense<'d> {
    type Error = <BufferedUart<'d> as ErrorType>::Error;
}

#[cfg(feature = "embassy-rp")]
impl<'d> Read for RpUartCarrierSense<'d> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        Read::read(&mut self.uart, buf).await
    }
}

#[cfg(feature = "embassy-rp")]
impl<'d> Write for RpUartCarrierSense<'d> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        Write::write(&mut self.uart, buf).await
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        Write::flush(&mut self.uart).await
    }
}

#[cfg(feature = "embassy-rp")]
impl<'d> CarrierSenseUart for RpUartCarrierSense<'d> {
    async fn wait_bus_idle(
        &mut self,
        idle_for_us: u64,
        sample_interval_us: u64,
        timeout_us: u64,
    ) -> Result<(), BusWaitError<Self::Error>> {
        let start = Instant::now();
        let deadline = start
            .checked_add(Duration::from_micros(timeout_us))
            .unwrap_or(start);
        let sample_us = sample_interval_us.max(1);
        let mut quiet_us = 0u64;

        while quiet_us < idle_for_us {
            let now = Instant::now();
            if now >= deadline {
                return Err(BusWaitError::Timeout);
            }
            let remaining = deadline.saturating_duration_since(now);

            let fr = self.regs.uartfr().read();
            let rx_buffered = if ReadReady::read_ready(&mut self.uart)
                .map_err(BusWaitError::Uart)?
            {
                let buffered: &[u8] = with_timeout(remaining, BufRead::fill_buf(&mut self.uart))
                    .await
                    .map_err(|_| BusWaitError::Timeout)?
                    .map_err(BusWaitError::Uart)?;
                !buffered.is_empty()
            } else {
                false
            };

            if fr.busy() || !fr.rxfe() || rx_buffered {
                quiet_us = 0;
            } else {
                quiet_us = quiet_us.saturating_add(sample_us);
            }

            let now = Instant::now();
            if now >= deadline {
                return Err(BusWaitError::Timeout);
            }
            let remaining = deadline.saturating_duration_since(now);
            let sleep_us = sample_us.min(remaining.as_micros().max(1));
            Timer::after(Duration::from_micros(sleep_us)).await;
        }

        Ok(())
    }

    async fn wait_tx_complete(
        &mut self,
        timeout_us: u64,
        poll_interval_us: u64,
    ) -> Result<(), BusWaitError<Self::Error>> {
        let start = Instant::now();
        let deadline = start
            .checked_add(Duration::from_micros(timeout_us))
            .unwrap_or(start);
        let flush_timeout = deadline.saturating_duration_since(Instant::now());
        with_timeout(flush_timeout, Write::flush(&mut self.uart))
            .await
            .map_err(|_| BusWaitError::Timeout)?
            .map_err(BusWaitError::Uart)?;

        let poll_us = poll_interval_us.clamp(MIN_TX_POLL_INTERVAL_US, MAX_TX_POLL_INTERVAL_US);
        while self.regs.uartfr().read().busy() {
            let now = Instant::now();
            if now >= deadline {
                return Err(BusWaitError::Timeout);
            }
            let remaining = deadline.saturating_duration_since(now);
            let sleep_us = poll_us.min(remaining.as_micros().max(1));
            Timer::after(Duration::from_micros(sleep_us)).await;
        }

        Ok(())
    }
}
