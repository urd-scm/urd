//! The filter of system calls that locks a worker down, built with `seccompiler`.
//!
//! An allow-list: the calls below, with the arguments they say, and nothing else. Any other
//! call, or a call made through another interface of the processor (the 32-bit calls of an
//! x86-64 machine, which the kernel tells by their architecture, or the x32 numbers, which
//! are none of these), kills the whole process at once. What a worker needs is memory, its
//! two pipes, and its end; the rest of what a program does lazily (the seeds of hash maps,
//! the first allocations, the grammars' first parse) it does before the filter goes on.
//!
//! The numbers of the calls are written for the two processors the sandbox is built for:
//! they are the kernel's interface, which never changes (see `asm/unistd_64.h` for x86-64,
//! `asm-generic/unistd.h` for 64-bit Arm). The tests check them against the kernel's headers
//! where those are installed, and check the filter, as the kernel will run it, for both.

use std::collections::BTreeMap;

use seccompiler::{
    BackendError, BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition,
    SeccompFilter, SeccompRule, TargetArch,
};

/// `PROT_EXEC`: memory that may run code. The same on both processors.
pub(crate) const PROT_EXEC: u64 = 0x4;

/// `MAP_ANONYMOUS`: memory that no file backs. The same on both processors.
pub(crate) const MAP_ANONYMOUS: u64 = 0x20;

/// The descriptor a worker reads its requests from: its standard input.
pub(crate) const REQUESTS: u64 = 0;

/// The descriptor a worker writes its answers to: its standard output.
pub(crate) const ANSWERS: u64 = 1;

/// What a call's arguments must be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Arguments {
    /// Any.
    Any,
    /// The first, a descriptor, is this one.
    Descriptor(u64),
    /// Memory no file backs, which can't run code: `PROT_EXEC` off in the protection (the
    /// third argument), `MAP_ANONYMOUS` on in the flags (the fourth).
    AnonymousData,
}

/// A system call a worker may make.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Allowed {
    /// Its name.
    #[cfg_attr(not(test), allow(dead_code, reason = "read by the tests"))]
    pub(crate) name: &'static str,
    /// Its number on x86-64.
    pub(crate) x86_64: i64,
    /// Its number on 64-bit Arm (`aarch64`).
    pub(crate) aarch64: i64,
    /// What its arguments must be.
    pub(crate) arguments: Arguments,
}

/// Every system call a worker may make, and why:
///
/// - `read` of its requests and `write` of its answers, on those two pipes only;
/// - memory, for the parser and the merge: `brk` and `mmap` (of memory no file backs, which
///   can't run code) as the allocator grows, `mremap` as it grows or moves a large block,
///   `munmap` as it gives one back;
/// - `exit_group`, at its end.
///
/// Found by running workers under the filter with every other call logged, on merges of
/// real files up to the largest input: these are all they make. Nothing else a program's
/// runtime may do is allowed: a worker has one thread, so no lock ever waits (`futex`); it
/// handles no signal (`rt_sigreturn`, `sigaltstack`, `rt_sigprocmask`); it reads no clock.
/// A path of the allocator or the runtime that would make another call kills the worker,
/// and its file is left to the line merge, as for any worker that fails.
pub(crate) const ALLOWED: &[Allowed] = &[
    Allowed {
        name: "read",
        x86_64: 0,
        aarch64: 63,
        arguments: Arguments::Descriptor(REQUESTS),
    },
    Allowed {
        name: "write",
        x86_64: 1,
        aarch64: 64,
        arguments: Arguments::Descriptor(ANSWERS),
    },
    Allowed {
        name: "brk",
        x86_64: 12,
        aarch64: 214,
        arguments: Arguments::Any,
    },
    Allowed {
        name: "mmap",
        x86_64: 9,
        aarch64: 222,
        arguments: Arguments::AnonymousData,
    },
    Allowed {
        name: "mremap",
        x86_64: 25,
        aarch64: 216,
        arguments: Arguments::Any,
    },
    Allowed {
        name: "munmap",
        x86_64: 11,
        aarch64: 215,
        arguments: Arguments::Any,
    },
    Allowed {
        name: "exit_group",
        x86_64: 231,
        aarch64: 94,
        arguments: Arguments::Any,
    },
];

impl Allowed {
    /// Its number on `arch`.
    pub(crate) fn number(&self, arch: TargetArch) -> i64 {
        match arch {
            TargetArch::aarch64 => self.aarch64,
            // The filter is built for these two processors only.
            _ => self.x86_64,
        }
    }

    fn rules(&self) -> Result<Vec<SeccompRule>, BackendError> {
        let masked = |index, mask, value| {
            SeccompCondition::new(
                index,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::MaskedEq(mask),
                value,
            )
        };
        Ok(match self.arguments {
            Arguments::Any => Vec::new(),
            // A descriptor is an `int`: its low 32 bits are what the kernel reads.
            Arguments::Descriptor(descriptor) => {
                vec![SeccompRule::new(vec![SeccompCondition::new(
                    0,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Eq,
                    descriptor,
                )?])?]
            }
            Arguments::AnonymousData => vec![SeccompRule::new(vec![
                masked(2, PROT_EXEC, 0)?,
                masked(3, MAP_ANONYMOUS, MAP_ANONYMOUS)?,
            ])?],
        })
    }
}

/// The filter's program for the processor `arch`: the calls of [`ALLOWED`] allowed, and
/// every other call met with `otherwise`, which is to kill the process in a worker.
///
/// # Errors
///
/// If `seccompiler` refuses the rules: it never does for these.
pub(crate) fn program(
    arch: TargetArch,
    otherwise: SeccompAction,
) -> Result<BpfProgram, BackendError> {
    let mut rules = BTreeMap::new();
    for allowed in ALLOWED {
        rules.insert(allowed.number(arch), allowed.rules()?);
    }
    SeccompFilter::new(rules, otherwise, SeccompAction::Allow, arch)?.try_into()
}

/// The processor this program runs on, as `seccompiler` names it.
pub(crate) fn host() -> TargetArch {
    if cfg!(target_arch = "aarch64") {
        TargetArch::aarch64
    } else {
        TargetArch::x86_64
    }
}

/// Sets the filter on the calling thread, which must be the process's only thread, after
/// `no_new_privs` (which `seccompiler` sets first): from then on, a call the filter doesn't
/// allow kills the process. With `log` (in tests only), a call the filter doesn't allow is
/// logged by the kernel and made: the way to find what a worker calls.
///
/// # Errors
///
/// The error number of the system if the kernel refuses the filter (a kernel without
/// seccomp), or `EINVAL` if `seccompiler` refuses the rules.
pub(crate) fn apply(log: bool) -> Result<(), i32> {
    const EINVAL: i32 = 22;
    let otherwise = if log {
        SeccompAction::Log
    } else {
        SeccompAction::KillProcess
    };
    let program = program(host(), otherwise).map_err(|_| EINVAL)?;
    seccompiler::apply_filter(&program).map_err(|error| match error {
        seccompiler::Error::Prctl(error) | seccompiler::Error::Seccomp(error) => {
            error.raw_os_error().unwrap_or(EINVAL)
        }
        _ => EINVAL,
    })
}

#[cfg(test)]
mod tests;
