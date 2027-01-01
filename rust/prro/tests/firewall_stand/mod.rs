//! A Windows firewall for the tests: it keeps the names of its rules and what it was told, and may be
//! made to refuse as the real one does.

use std::collections::BTreeSet;
use std::io;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use prro::runtime::ingress::firewall::{Firewall, Netsh};

/// Where the program lies in these tests: a path with spaces, as an installation has.
pub const PROGRAM: &str = r"C:\Program Files\PRRO Gateway\prro.exe";

#[derive(Clone, Copy, PartialEq)]
pub enum Way {
    Obeys,
    /// The caller is no administrator: it may look, and change nothing.
    NoRights,
    /// There is no `netsh`.
    Absent,
}

pub struct FakeNetsh {
    way: Mutex<Way>,
    rules: Mutex<BTreeSet<String>>,
    told: Mutex<Vec<Vec<String>>>,
}

impl FakeNetsh {
    pub fn new(way: Way) -> Arc<Self> {
        Arc::new(Self {
            way: Mutex::new(way),
            rules: Mutex::default(),
            told: Mutex::default(),
        })
    }

    pub fn firewall(self: &Arc<Self>) -> Firewall {
        Firewall::through(Arc::clone(self) as Arc<dyn Netsh>, PROGRAM)
    }

    pub fn now(&self, way: Way) {
        *self.way.lock().unwrap() = way;
    }

    /// The names of the rules there are, as `netsh` is told them.
    pub fn rules(&self) -> Vec<String> {
        self.rules.lock().unwrap().iter().cloned().collect()
    }

    /// What it was told to change since the last call; the looks are left out.
    pub fn changes(&self) -> Vec<Vec<String>> {
        let told = std::mem::take(&mut *self.told.lock().unwrap());
        told.into_iter().filter(|args| args[2] != "show").collect()
    }
}

#[async_trait]
impl Netsh for FakeNetsh {
    async fn run(&self, args: &[String]) -> io::Result<i32> {
        self.told.lock().unwrap().push(args.to_vec());
        assert_eq!(&args[..2], ["advfirewall", "firewall"]);
        assert_eq!(args[3], "rule");
        let (verb, name) = (args[2].as_str(), args[4].clone());
        let way = *self.way.lock().unwrap();
        let mut rules = self.rules.lock().unwrap();
        let done = match (way, verb) {
            (Way::Absent, _) => {
                let why = "program not found";
                Err(io::Error::new(io::ErrorKind::NotFound, why))?
            }
            (_, "show") => rules.contains(&name),
            (Way::NoRights, _) => false,
            (Way::Obeys, "add") => {
                rules.insert(name);
                true
            }
            (Way::Obeys, "delete") => rules.remove(&name),
            (Way::Obeys, other) => panic!("netsh was told {other:?}"),
        };
        Ok(i32::from(!done))
    }
}
