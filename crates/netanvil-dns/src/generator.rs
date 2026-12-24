//! Simple round-robin DNS request generator.

use std::net::SocketAddr;

use netanvil_types::dns_spec::{DnsQueryType, DnsRequestSpec};
use netanvil_types::target::{TargetChanges, Targets};
use netanvil_types::{GenerateError, RequestContext, RequestGenerator};

/// Generates DNS queries cycling through servers and domains.
///
/// Consecutive queries go to consecutive servers, and every server is asked
/// for every domain.
pub struct SimpleDnsGenerator {
    servers: Vec<SocketAddr>,
    domains: Vec<String>,
    query_type: DnsQueryType,
    recursion: bool,
    index: usize,
}

impl SimpleDnsGenerator {
    pub fn new(
        servers: Vec<SocketAddr>,
        domains: Vec<String>,
        query_type: DnsQueryType,
        recursion: bool,
    ) -> Self {
        Self {
            servers,
            domains,
            query_type,
            recursion,
            index: 0,
        }
    }
}

impl RequestGenerator for SimpleDnsGenerator {
    type Spec = DnsRequestSpec;

    fn generate(&mut self, _ctx: &RequestContext) -> Result<DnsRequestSpec, GenerateError> {
        let (servers, domains) = (self.servers.len(), self.domains.len());
        let server = self.servers[self.index % servers];
        // Advancing both by one repeats after lcm(servers, domains) queries,
        // which misses combinations unless the counts are coprime. Shift the
        // domains by one each time that happens.
        let shift = self.index / lcm(servers, domains);
        let domain = self.domains[(self.index + shift) % domains].clone();
        self.index += 1;

        Ok(DnsRequestSpec {
            server,
            query_name: domain,
            query_type: self.query_type,
            recursion: self.recursion,
            dnssec: false,
            txid: 0,
        })
    }

    fn update_targets(&mut self, targets: Targets) {
        if !targets.addrs().is_empty() {
            self.servers = targets.addrs().to_vec();
            self.index = 0;
        }
    }

    fn target_changes(&self) -> TargetChanges {
        TargetChanges::Taken
    }
}

fn lcm(a: usize, b: usize) -> usize {
    let (mut gcd, mut rest) = (a, b);
    while rest != 0 {
        (gcd, rest) = (rest, gcd % rest);
    }
    a / gcd * b
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_types::Protocol;
    use std::collections::HashSet;
    use std::time::Instant;

    fn context() -> RequestContext {
        let now = Instant::now();
        RequestContext {
            request_id: 0,
            intended_time: now,
            sent_time: now,
            actual_time: now,
            dispatch_time: now,
            core_id: 0,
            is_sampled: false,
            session_id: None,
        }
    }

    #[test]
    fn every_server_gets_every_domain() {
        for (servers, domains) in [(1, 1), (2, 2), (4, 6), (6, 4), (3, 5), (1, 4), (4, 1)] {
            let mut generator = SimpleDnsGenerator::new(
                (0..servers)
                    .map(|i| SocketAddr::from(([127, 0, 0, 1], 5300 + i)))
                    .collect(),
                (0..domains).map(|i| format!("d{i}.test")).collect(),
                DnsQueryType::A,
                true,
            );
            let mut pairs = HashSet::new();
            for i in 0..servers * domains {
                let spec = generator.generate(&context()).unwrap();
                assert_eq!(spec.server.port(), 5300 + i % servers);
                pairs.insert((spec.server, spec.query_name));
            }
            assert_eq!(pairs.len(), usize::from(servers * domains));
        }
    }

    #[test]
    fn new_servers_are_taken() {
        let server = |port| SocketAddr::from(([127, 0, 0, 1], port));
        let domains = vec!["d.test".into()];
        let mut generator =
            SimpleDnsGenerator::new(vec![server(1)], domains, DnsQueryType::A, true);
        assert!(generator.target_changes().check().is_ok());
        let new = vec!["127.0.0.1:2".into()];
        generator.update_targets(Targets::resolve(new, Protocol::Dns).unwrap());
        assert_eq!(generator.generate(&context()).unwrap().server, server(2));
    }
}
