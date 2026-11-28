# Architecture Decision Records

Significant, hard-to-reverse decisions are recorded here as short ADRs. A change to the design in `docs/design/` that contradicts an accepted ADR needs a new ADR that supersedes it.

| ADR | Title | Status |
|---|---|---|
| [0001](0001-architecture.md) | Microkernel architecture: three planes, six concepts, invariants | Accepted |
| [0002](0002-licensing.md) | Licensing: AGPL core, MIT SDK and interfaces | Accepted |
| [0003](0003-first-venues.md) | First venues: Coinbase and Kraken | Accepted |
| [0004](0004-start-with-few-crates.md) | Start with ~10 crates; split on demand (amended: ports in `fta-spi`) | Accepted |
| [0005](0005-dependency-versions.md) | Dependency versions for the heavy stack (M0 spike) | Accepted |

Template: [`template.md`](template.md).
