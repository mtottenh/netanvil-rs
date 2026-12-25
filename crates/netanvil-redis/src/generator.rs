//! Simple round-robin Redis request generator.

use std::net::SocketAddr;

use bytes::Bytes;
use netanvil_types::redis_spec::RedisRequestSpec;
use netanvil_types::target::{TargetChanges, Targets};
use netanvil_types::{GenerateError, RequestContext, RequestGenerator};

/// Generates identical Redis commands, cycling through targets round-robin.
///
/// For dynamic command generation, use a plugin-backed generator (Lua, WASM, Rhai).
pub struct SimpleRedisGenerator {
    targets: Vec<SocketAddr>,
    command: String,
    args_template: Vec<Bytes>,
    index: usize,
}

impl SimpleRedisGenerator {
    pub fn new(targets: Vec<SocketAddr>, command: String, args_template: Vec<String>) -> Self {
        Self {
            targets,
            command,
            args_template: args_template.into_iter().map(Bytes::from).collect(),
            index: 0,
        }
    }
}

impl RequestGenerator for SimpleRedisGenerator {
    type Spec = RedisRequestSpec;

    fn generate(&mut self, _context: &RequestContext) -> Result<RedisRequestSpec, GenerateError> {
        let target = self.targets[self.index % self.targets.len()];
        self.index += 1;

        Ok(RedisRequestSpec {
            target,
            command: self.command.clone(),
            args: self.args_template.clone(),
        })
    }

    fn update_targets(&mut self, targets: Targets) {
        if !targets.addrs().is_empty() {
            self.targets = targets.addrs().to_vec();
            self.index = 0;
        }
    }

    fn target_changes(&self) -> TargetChanges {
        TargetChanges::Taken
    }
}
