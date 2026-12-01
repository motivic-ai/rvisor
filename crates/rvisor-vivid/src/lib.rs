//! Vivid, the rvisor virtual machine monitor.
//!
//! A second job runtime beside the warden: the guest is a whole operating system with its own
//! kernel, and this crate is the small machine around it. See `AGENTS.md` in this crate for the
//! brief and `docs/designs/vivid-machine.md` for the design.

#![forbid(unsafe_code)]
