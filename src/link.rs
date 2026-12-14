use crate::{
    CanChannel, CanDevice, Device, Version,
    api::{Event, Session},
};
use commkit::{ConfigurableLink, DataLink};
use commkit_link_can::{
    CanBusConfig, CanBusState, CanDataLink, CanError, CanErrorCounters, CanFilter,
    CanFilterBackend, CanFilterError, CanFrame, CanRxQueueId, CanRxQueues, TrackedCan,
};
use std::collections::VecDeque;

const RX_CAPACITY: usize = 4096;
type Result<T> = std::result::Result<T, CanError>;

enum Tx {
    Idle,
    Pending { frame: CanFrame, handle: u32 },
    Complete(Result<()>),
}

/// One raw Classic CAN channel. DLL calls are synchronous and reads are nonblocking.
pub struct CanLink {
    device: Device,
    channel: CanChannel,
    session: Option<Session>,
    config: Option<CanBusConfig>,
    state: CanBusState,
    tx: Tx,
    tracked: bool,
    next_handle: u32,
    received: VecDeque<CanFrame>,
    filters: Option<Vec<CanFilter>>,
    staged: Vec<CanFilter>,
    load_error: Option<String>,
}
impl CanLink {
    pub fn new(device: &CanDevice) -> Self {
        Device::new(device, false).can_link(CanChannel::Standard)
    }
    pub(crate) fn from_device(device: Device, channel: CanChannel) -> Self {
        Self {
            device,
            channel,
            session: None,
            config: None,
            state: CanBusState::Closed,
            tx: Tx::Idle,
            tracked: false,
            next_handle: 1,
            received: VecDeque::new(),
            filters: None,
            staged: vec![],
            load_error: None,
        }
    }
    /// DLL loader diagnostic or the failed pass-thru setup call and status.
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }
    fn session(&self) -> Result<&Session> {
        match self.state {
            CanBusState::Closed => Err(CanError::NotOpen),
            CanBusState::BusOff => Err(CanError::BusOff),
            _ => self.session.as_ref().ok_or(CanError::NotOpen),
        }
    }
    fn observe<T>(&mut self, result: Result<T>) -> Result<T> {
        match result {
            Err(CanError::NotOpen) => {
                self.state = CanBusState::Closed;
                self.session = None;
                self.tx = Tx::Idle;
                self.tracked = false;
                self.received.clear();
            }
            Err(CanError::BusOff) => self.state = CanBusState::BusOff,
            _ => {}
        }
        result
    }
    fn require_idle(&mut self) -> Result<()> {
        if self.tracked || (!matches!(self.tx, Tx::Idle) && !self.poll_tx()?) {
            return Err(CanError::TxBusy);
        }
        Ok(())
    }
    // Both revisions multiplex wire traffic and TX indications on the RX queue.
    fn pump(&mut self, waiting: bool) -> Result<()> {
        for _ in 0..32 {
            let event = self.session()?.read();
            let Some(event) = self.observe(event)? else {
                break;
            };
            match event {
                Event::Frame(f) => {
                    if let Some(filters) = &self.filters
                        && !accepts(filters, &f)
                    {
                        continue;
                    }
                    if self.received.len() == RX_CAPACITY {
                        return Err(CanError::Overrun);
                    }
                    self.received.push_back(f);
                    if !waiting {
                        break;
                    }
                }
                Event::Echo(echo)
                    if self.device.info.driver.version == Version::V0404
                        && matches!(self.tx,Tx::Pending{frame,..} if frame==echo) =>
                {
                    self.tx = Tx::Complete(Ok(()));
                }
                Event::Done(id, ok) if matches!(self.tx,Tx::Pending{handle,..} if handle==id) => {
                    self.tx = Tx::Complete(if ok {
                        Ok(())
                    } else {
                        Err(CanError::TransmitFailed)
                    });
                }
                _ => {}
            }
            if waiting && matches!(self.tx, Tx::Complete(_)) {
                break;
            }
        }
        Ok(())
    }
}

impl DataLink for CanLink {
    type Packet = CanFrame;
    type PhysicalConfig = CanBusConfig;
    type Error = CanError;

    fn send(&mut self, frame: &CanFrame) -> Result<()> {
        self.require_idle()?;
        frame.validate()?;
        if frame.fd {
            return Err(CanError::FdNotSupported);
        }
        if frame.rtr {
            return Err(CanError::Unsupported);
        }
        let handle = self.next_handle;
        let result = self.session()?.send(frame, handle);
        self.observe(result)?;
        self.next_handle = handle.wrapping_add(1).max(1);
        self.tx = Tx::Pending {
            frame: *frame,
            handle,
        };
        Ok(())
    }
    fn recv(&mut self) -> Result<Option<CanFrame>> {
        self.session()?;
        if self.received.is_empty() {
            self.pump(false)?
        }
        Ok(self.received.pop_front())
    }
}
impl TrackedCan for CanLink {
    fn send_tracked(&mut self, frame: &CanFrame) -> Result<()> {
        self.send(frame)?;
        self.tracked = true;
        Ok(())
    }
    fn poll_tx(&mut self) -> Result<bool> {
        self.session()?;
        if matches!(self.tx, Tx::Pending { .. })
            && let Err(e) = self.pump(true)
        {
            self.abort_tracked();
            return Err(e);
        }
        if matches!(self.tx, Tx::Pending { .. }) {
            return Ok(false);
        }
        self.tracked = false;
        if let Tx::Complete(result) = std::mem::replace(&mut self.tx, Tx::Idle) {
            result?;
        }
        Ok(true)
    }
    fn abort_tracked(&mut self) {
        self.tracked = false;
        if matches!(
            std::mem::replace(&mut self.tx, Tx::Idle),
            Tx::Pending { .. }
        ) && let Some(s) = &self.session
            && s.cancel().is_err()
        {
            // Never reuse an ambiguous completion after failed cancellation.
            self.session = None;
            self.state = CanBusState::Closed;
        }
    }
}
impl CanDataLink for CanLink {
    fn open(&mut self, config: &CanBusConfig) -> Result<()> {
        self.verify_config(config)?;
        if self.state == CanBusState::ErrorActive {
            return self.apply_config(config);
        }
        if self.session.is_some() {
            self.close()?
        }
        self.load_error = None;
        self.session = Some(
            self.device
                .connect(self.channel, config.baud_rate)
                .map_err(|(error, detail)| {
                    self.load_error = Some(detail);
                    error
                })?,
        );
        self.config = Some(*config);
        self.state = CanBusState::ErrorActive;
        Ok(())
    }
    fn close(&mut self) -> Result<()> {
        self.abort_tracked();
        self.state = CanBusState::Closed;
        self.config = None;
        self.received.clear();
        if let Some(mut session) = self.session.take() {
            session.close()?;
        }
        Ok(())
    }
    fn state(&self) -> CanBusState {
        self.state
    }
    fn error_counters(&self) -> CanErrorCounters {
        CanErrorCounters::default()
    }
}
impl Drop for CanLink {
    fn drop(&mut self) {
        let _ = self.close();
    }
}
impl ConfigurableLink for CanLink {
    fn verify_config(&self, cfg: &CanBusConfig) -> Result<()> {
        if cfg.fd_enabled || cfg.fd_baud_rate.is_some() {
            return Err(CanError::FdNotSupported);
        }
        if cfg.listen_only {
            return Err(CanError::Unsupported);
        }
        if cfg.baud_rate == 0 {
            return Err(CanError::UnsupportedBitTiming);
        }
        Ok(())
    }
    fn apply_config(&mut self, cfg: &CanBusConfig) -> Result<()> {
        self.session()?;
        let previous = self.config.ok_or(CanError::NotOpen)?;
        self.verify_config(cfg)?;
        self.require_idle()?;
        if *cfg == previous {
            return Ok(());
        }
        self.close()?;
        if let Err(error) = self.open(cfg) {
            self.open(&previous)?;
            return Err(error);
        }
        Ok(())
    }
}
impl CanRxQueues for CanLink {
    fn queue_count(&self) -> usize {
        1
    }
    fn recv_queue(&mut self, q: CanRxQueueId) -> Result<Option<CanFrame>> {
        if q.0 != 0 {
            return Err(CanError::Unsupported);
        }
        self.recv()
    }
}

fn accepts(filters: &[CanFilter], frame: &CanFrame) -> bool {
    filters.iter().any(|filter| filter.matches(frame.id))
}
impl CanFilterBackend for CanLink {
    fn begin(&mut self) {
        self.staged.clear()
    }
    fn add(&mut self, f: CanFilter) -> std::result::Result<(), CanFilterError> {
        if !f.is_valid() {
            return Err(CanFilterError::InvalidFilter);
        }
        self.staged.push(f);
        Ok(())
    }
    fn commit(&mut self) -> std::result::Result<(), CanFilterError> {
        let active = self.filters.get_or_insert_default();
        std::mem::swap(active, &mut self.staged);
        self.staged.clear();
        self.received.retain(|f| accepts(active, f));
        Ok(())
    }
    fn abort(&mut self) {
        self.staged.clear()
    }
}
