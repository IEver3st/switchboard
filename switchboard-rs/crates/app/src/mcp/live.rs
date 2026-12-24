use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use crate::pipe::{self, PipeWriter};
use crate::protocol::{Event, Request, ServiceState};
use crate::ui::task::Job;

const FIRST_STATE: Duration = Duration::from_secs(10);
const CANCEL_CHECK: Duration = Duration::from_millis(200);

pub static ONE_SAVE_AT_A_TIME: Mutex<()> = Mutex::new(());

pub struct Live {
    writer: PipeWriter,
    events: Receiver<Event>,
    pub state: Box<ServiceState>,
}

impl Live {
    pub fn open(job: &Job) -> Result<Live> {
        let Ok(mut conn) = pipe::connect() else {
            bail!("Switchboard isn't running. Use open_switchboard to start it.");
        };
        pipe::send(&mut conn.writer, &Request::Subscribe)?;
        let (tx, events) = channel();
        let reader = conn.reader;
        std::thread::Builder::new().name("mcp-events".into()).spawn(move || pipe::read_while::<Event>(reader, |e| tx.send(e).is_ok()))?;
        let deadline = Instant::now() + FIRST_STATE;
        loop {
            job.check()?;
            match events.recv_timeout(CANCEL_CHECK) {
                Ok(Event::State { state }) => return Ok(Live { writer: conn.writer, events, state }),
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
                Err(_) => bail!("Switchboard didn't answer."),
            }
        }
    }

    pub fn send(&mut self, request: &Request) -> Result<()> {
        pipe::send(&mut self.writer, request).map_err(|_| anyhow::anyhow!("Switchboard stopped answering."))
    }

    pub fn wait<T>(&mut self, limit: Duration, job: &Job, mut wanted: impl FnMut(&ServiceState, Option<&Event>) -> Option<Result<T>>) -> Result<Option<T>> {
        let deadline = Instant::now() + limit;
        loop {
            job.check()?;
            let found = match self.events.recv_timeout(CANCEL_CHECK) {
                Ok(Event::State { state }) => {
                    self.state = state;
                    wanted(&self.state, None)
                }
                Ok(Event::Shutdown) => bail!("Switchboard was closed."),
                Ok(Event::Restarting) => bail!("Switchboard is restarting. Try again in a few seconds."),
                Ok(event) => wanted(&self.state, Some(&event)),
                Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => None,
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => bail!("Switchboard stopped answering."),
            };
            if let Some(found) = found {
                return found.map(Some);
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
        }
    }
}
