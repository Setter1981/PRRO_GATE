//! Printers that are not there: a device per printer key that does what its script says and writes
//! down everything that happened to it, in one order for all of them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use print_contract::v2::SerialPortInfo;
use print_contract::{reason, DriverPage};
use print_service::config::{Platform, Target};
use print_service::described::key_of;
use print_service::device::{Device, DeviceError, DeviceFuture, Handover};
use print_service::driver::Pen;
use print_service::printers::Systems;
use print_service::serial::{
    Fault as PortFault, Line, PortLook, SerialError, SerialPort, SerialSettings, SerialSystem, Step,
};
use tokio::time::Instant;

/// What a printer does with a job from now on. (One that is reached but not ready, without paper, is
/// not here: a job is not checked against that until the piece with the printer's status query.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Prints a job in this many milliseconds.
    Works(u64),
    /// Cannot be reached.
    Refuses,
    /// Takes so many thousandths of a job (less than all) and fails.
    Breaks(usize),
    /// Takes so many thousandths of a job and then nothing until the time is out; does not answer a
    /// look.
    Hangs(usize),
}

/// How long a look at a printer that answers takes.
pub const LOOK: Duration = Duration::from_millis(5);

/// One job given to a device.
#[derive(Debug, Clone)]
pub struct Attempt {
    pub key: String,
    pub job_id: String,
    pub bytes: Vec<u8>,
    /// How many of the bytes the printer took.
    pub taken: usize,
    /// What the printer did with it.
    pub fault: Fault,
    pub begun: Moment,
    /// When the device answered, and what: `Err` with the reason code. `None`: not yet, or given up.
    pub ended: Option<(Moment, Result<(), &'static str>)>,
}

impl Attempt {
    pub fn has(&self, word: &str) -> bool {
        self.bytes.windows(word.len()).any(|w| w == word.as_bytes())
    }

    /// What it came to, if that was before `moment`.
    pub fn result_before(&self, moment: Moment) -> Option<Result<(), &'static str>> {
        let ended = self.ended.filter(|(at, _)| at.n < moment.n);
        ended.map(|(_, result)| result)
    }
}

/// One look at a device.
#[derive(Debug, Clone)]
pub struct Look {
    pub key: String,
    pub begun: Moment,
    /// `None`: given up.
    pub ended: Option<(Moment, bool)>,
}

/// When something happened: its place in the order of everything, and the time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moment {
    pub n: u64,
    /// Milliseconds since the start.
    pub ms: u64,
}

/// A device that was made.
#[derive(Debug, Clone)]
pub struct Made {
    pub key: String,
    pub at: Moment,
    pub gone: bool,
    /// Jobs and looks it is busy with now.
    in_hand: usize,
}

struct Seen {
    started: Instant,
    moments: u64,
    faults: BTreeMap<String, Fault>,
    attempts: Vec<Attempt>,
    looks: Vec<Look>,
    made: Vec<Made>,
    /// Rules seen broken at the very moment.
    broken: Vec<String>,
}

impl Seen {
    fn tick(&mut self) -> Moment {
        self.moments += 1;
        Moment {
            n: self.moments,
            ms: self.started.elapsed().as_millis() as u64,
        }
    }
}

/// Everything that happens to the fake printers.
pub struct World(Mutex<Seen>);

impl World {
    /// To be made on the clock the case runs on.
    pub fn new() -> Arc<World> {
        Arc::new(World(Mutex::new(Seen {
            started: Instant::now(),
            moments: 0,
            faults: BTreeMap::new(),
            attempts: Vec::new(),
            looks: Vec::new(),
            made: Vec::new(),
            broken: Vec::new(),
        })))
    }

    fn with<T>(&self, f: impl FnOnce(&mut Seen) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }

    pub fn tick(&self) -> Moment {
        self.with(Seen::tick)
    }

    pub fn set(&self, key: &str, fault: Fault) {
        self.with(|s| s.faults.insert(key.to_string(), fault));
    }

    pub fn fault(&self, key: &str) -> Fault {
        self.with(|s| s.faults.get(key).copied().unwrap_or(Fault::Works(3)))
    }

    pub fn attempts(&self) -> Vec<Attempt> {
        self.with(|s| s.attempts.clone())
    }

    pub fn looks(&self) -> Vec<Look> {
        self.with(|s| s.looks.clone())
    }

    pub fn made(&self) -> Vec<Made> {
        self.with(|s| s.made.clone())
    }

    /// The keys of the devices that are there now.
    pub fn live(&self) -> BTreeSet<String> {
        let here = |m: Made| (!m.gone).then_some(m.key);
        self.made().into_iter().filter_map(here).collect()
    }

    pub fn broken(&self) -> Vec<String> {
        self.with(|s| s.broken.clone())
    }

    /// The systems of a Windows build whose devices are these printers.
    pub fn systems(self: &Arc<World>) -> Systems {
        let world = self.clone();
        Systems {
            platform: Platform::Windows,
            spooler: None,
            drawer: None,
            serial: Some(Arc::new(NoPorts)),
            devices: Arc::new(move |ps, systems, write_timeout| {
                let key = key_of(&ps.target, systems.platform);
                Arc::new(Paper {
                    number: world.make(&key),
                    world: world.clone(),
                    key,
                    serial: matches!(ps.target, Target::Serial(_)),
                    write_timeout,
                })
            }),
        }
    }

    fn make(&self, key: &str) -> usize {
        self.with(|s| {
            let at = s.tick();
            if s.made.iter().any(|m| m.key == key && m.in_hand > 0) {
                s.broken
                    .push(format!("{key} was made anew while its device was busy"));
            }
            s.made.push(Made {
                key: key.to_string(),
                at,
                gone: false,
                in_hand: 0,
            });
            s.made.len() - 1
        })
    }
}

struct Paper {
    world: Arc<World>,
    key: String,
    /// Its place in the list of the devices made.
    number: usize,
    serial: bool,
    write_timeout: Duration,
}

/// A job or a look in hand, until it is over or given up.
struct InHand<'a>(&'a Paper);

impl<'a> InHand<'a> {
    fn new(p: &'a Paper) -> InHand<'a> {
        p.world.with(|s| s.made[p.number].in_hand += 1);
        InHand(p)
    }
}

impl Drop for InHand<'_> {
    fn drop(&mut self) {
        self.0.world.with(|s| s.made[self.0.number].in_hand -= 1);
    }
}

impl Paper {
    async fn take(&self, job_id: &str, bytes: &[u8]) -> Result<Handover, DeviceError> {
        let _in_hand = InHand::new(self);
        let fault = self.world.fault(&self.key);
        let n = self.world.with(|s| {
            let begun = s.tick();
            let on_key = |a: &&Attempt| a.key == self.key;
            if s.attempts.iter().filter(on_key).any(|a| a.ended.is_none()) {
                s.broken
                    .push(format!("{}: two jobs on the printer at once", self.key));
            }
            if s.made[self.number + 1..].iter().any(|m| m.key == self.key) {
                s.broken.push(format!(
                    "{}: a job on a device whose place another one has",
                    self.key
                ));
            }
            s.attempts.push(Attempt {
                key: self.key.clone(),
                job_id: job_id.to_string(),
                bytes: bytes.to_vec(),
                taken: 0,
                fault,
                begun,
                ended: None,
            });
            s.attempts.len() - 1
        });
        let taken = |upto: usize| self.world.with(|s| s.attempts[n].taken = upto);
        let part = |thousandths: usize| bytes.len() * thousandths / 1000;
        let result = match fault {
            Fault::Works(ms) => {
                tokio::time::sleep(Duration::from_millis(ms / 2)).await;
                taken(bytes.len() / 2);
                tokio::time::sleep(Duration::from_millis(ms - ms / 2)).await;
                taken(bytes.len());
                Ok(())
            }
            Fault::Refuses => Err(reason::DEVICE_CONNECT),
            Fault::Breaks(at) => {
                tokio::time::sleep(Duration::from_millis(1)).await;
                taken(part(at));
                Err(reason::DEVICE_WRITE)
            }
            Fault::Hangs(at) => {
                taken(part(at));
                tokio::time::sleep(self.write_timeout).await;
                Err(reason::DEVICE_TIMEOUT)
            }
        };
        self.world.with(|s| {
            let at = s.tick();
            s.attempts[n].ended = Some((at, result));
        });
        result
            .map(|()| Handover::Taken)
            .map_err(|code| DeviceError::new(code, "the script says so"))
    }

    async fn see(&self) -> Result<(), DeviceError> {
        let _in_hand = InHand::new(self);
        let n = self.world.with(|s| {
            let begun = s.tick();
            s.looks.push(Look {
                key: self.key.clone(),
                begun,
                ended: None,
            });
            s.looks.len() - 1
        });
        let result = match self.world.fault(&self.key) {
            Fault::Works(_) | Fault::Breaks(_) => {
                tokio::time::sleep(LOOK).await;
                Ok(())
            }
            Fault::Refuses => Err(DeviceError::new(reason::DEVICE_CONNECT, "refused")),
            Fault::Hangs(_) => std::future::pending().await,
        };
        self.world.with(|s| {
            let at = s.tick();
            s.looks[n].ended = Some((at, result.is_ok()));
        });
        result
    }

    fn asked_as(&self, serial: bool) {
        if self.serial != serial {
            let said = format!("{}: asked as a printer of another kind", self.key);
            self.world.with(|s| s.broken.push(said));
        }
    }
}

impl Device for Paper {
    fn print<'a>(
        &'a self,
        job_id: &'a str,
        bytes: &'a [u8],
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        self.asked_as(false);
        Box::pin(self.take(job_id, bytes))
    }

    fn print_on<'a>(
        &'a self,
        job_id: &'a str,
        bytes: &'a [u8],
        _line: &'a Line,
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        self.asked_as(true);
        Box::pin(self.take(job_id, bytes))
    }

    fn look<'a>(
        &'a self,
        _pen: Option<&'a Pen>,
    ) -> DeviceFuture<'a, Result<Option<DriverPage>, DeviceError>> {
        self.asked_as(false);
        Box::pin(async { self.see().await.map(|()| None) })
    }

    fn look_on<'a>(&'a self, _line: &'a Line) -> DeviceFuture<'a, Result<PortLook, DeviceError>> {
        self.asked_as(true);
        Box::pin(async {
            self.see().await.map(|()| PortLook {
                held: false,
                text: "it opens".into(),
            })
        })
    }
}

impl Drop for Paper {
    fn drop(&mut self) {
        self.world.with(|s| s.made[self.number].gone = true);
    }
}

/// Serial ports that are only there for the service to have such a connection.
struct NoPorts;

impl SerialSystem for NoPorts {
    fn open(
        &self,
        port: &str,
        _settings: &SerialSettings,
        _exclusive: bool,
    ) -> Result<Box<dyn SerialPort>, SerialError> {
        Err(SerialError::new(Step::Open, PortFault::Failed, port))
    }

    fn list(&self) -> Result<Vec<SerialPortInfo>, String> {
        Ok(Vec::new())
    }
}
