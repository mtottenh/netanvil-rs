//! Which CPUs the tests of this process use.

use anyhow::Result;
use netanvil_core::placement::{self, CoreLayout};

/// For commands that generate load themselves: a layout is about one machine.
#[derive(clap::Args)]
pub struct CpuArgs {
    /// CPUs of the threads, instead of those that follow from the topology of
    /// the machine: "timer=0:workers=1-6:coordinator=7". Every test logs its
    /// layout in this form. The coordinator is optional. With --cores, only the
    /// first CPUs of the workers are used
    #[arg(long, value_name = "LAYOUT")]
    cpu_layout: Option<CoreLayout>,
}

impl CpuArgs {
    /// Fails if this process may not use the CPUs.
    pub fn apply(self) -> Result<()> {
        if let Some(layout) = self.cpu_layout {
            placement::choose_layout(layout)?;
        }
        Ok(())
    }
}
