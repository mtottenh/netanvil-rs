//! Which CPUs the tests of this process use.

use std::convert::Infallible;

use anyhow::{ensure, Result};
use netanvil_core::placement::{self, CoreLayout};

/// For commands that send requests themselves: a layout is about one machine.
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
    pub fn is_given(&self) -> bool {
        self.cpu_layout.is_some()
    }

    /// `cores` is the value of `--cores`. Fails if this process may not use the
    /// CPUs, or if there are too few.
    pub fn apply(self, cores: usize) -> Result<()> {
        let Some(layout) = self.cpu_layout else {
            return Ok(());
        };
        let workers = layout.workers.len();
        ensure!(
            cores <= workers,
            "--cores {cores} needs more CPUs than this --cpu-layout has for workers: {workers}"
        );
        Ok(placement::choose_layout(layout)?)
    }
}

/// For a leader, which sends none. The error says where the option belongs.
#[derive(clap::Args)]
pub struct NoCpuArgs {
    #[arg(long, hide = true, num_args = 0..=1, default_missing_value = "")]
    #[arg(value_parser = belongs_to_agents)]
    #[allow(dead_code)]
    cpu_layout: Option<Infallible>,
}

fn belongs_to_agents(_: &str) -> Result<Infallible, String> {
    Err(
        "a leader sends no requests itself, and a layout is about one machine: start each agent \
         with its own --cpu-layout"
            .into(),
    )
}
