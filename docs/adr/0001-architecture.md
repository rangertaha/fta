# 0001. Microkernel architecture: three planes, six concepts, invariants

- **Status**: Accepted
- **Date**: 2026-11-28

## Context
fta must let human and AI developers iterate quickly on trading agents, and run the successful ones safely. The same agent may run on a laptop alone, on one cloud server, or on a cluster.

## Decision
- **A small core with versioned extension points** (`docs/design/06-extensibility.md`).
- **Three planes**: research (autonomous, mergeable), control (Raft, approvals) and trading (single-writer, fail-closed). The only bridge from research to trading is a re-verified, human-approved promotion.
- **Six concepts**: Artifact, Workload, Service, Lease, Desired state, Strategy. Two dimensions apply to them: Principal and Mode.
- **Eleven invariants** (`docs/design/README.md` §0.6), each covered by tagged tests.

## Consequences
New features must be expressible as these concepts and must not break an invariant. Anything that would needs a new ADR.
