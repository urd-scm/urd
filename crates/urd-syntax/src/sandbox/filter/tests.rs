#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "a test reads the kernel's headers, where they are installed"
)]

use seccompiler::{SeccompAction, TargetArch, sock_filter};

use super::{ALLOWED, ANSWERS, Arguments, MAP_ANONYMOUS, PROT_EXEC, REQUESTS, program};

/// What the kernel answers to a call the filter allows.
const ALLOW: u32 = 0x7fff_0000;
/// What it answers to one that kills the process.
const KILL_PROCESS: u32 = 0x8000_0000;

/// The architectures as the kernel's audit tells them.
const AUDIT_X86_64: u32 = 0x3e | 0x8000_0000 | 0x4000_0000;
const AUDIT_AARCH64: u32 = 0xb7 | 0x8000_0000 | 0x4000_0000;
const AUDIT_I386: u32 = 0x3 | 0x4000_0000;

fn audit(arch: TargetArch) -> u32 {
    match arch {
        TargetArch::aarch64 => AUDIT_AARCH64,
        _ => AUDIT_X86_64,
    }
}

/// A system call as the filter sees it (`struct seccomp_data`).
#[derive(Clone, Copy, Debug)]
struct Call {
    nr: u32,
    arch: u32,
    args: [u64; 6],
}

impl Call {
    fn new(arch: TargetArch, nr: i64, args: [u64; 6]) -> Self {
        Self {
            nr: u32::try_from(nr).unwrap(),
            arch: audit(arch),
            args,
        }
    }

    /// The word at `offset` of `struct seccomp_data`, little-endian.
    fn word(&self, offset: u32) -> u32 {
        let mut data = [0u8; 64];
        data[0..4].copy_from_slice(&self.nr.to_le_bytes());
        data[4..8].copy_from_slice(&self.arch.to_le_bytes());
        for (index, arg) in self.args.iter().enumerate() {
            data[16 + index * 8..24 + index * 8].copy_from_slice(&arg.to_le_bytes());
        }
        let at = usize::try_from(offset).unwrap();
        u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
    }
}

/// Runs a classic BPF program of seccomp as the kernel does, for the instructions
/// `seccompiler` writes; any other instruction fails the test.
fn run(program: &[sock_filter], call: &Call) -> u32 {
    let mut accumulator = 0u32;
    let mut pc = 0usize;
    loop {
        let instruction = &program[pc];
        let k = instruction.k;
        let jump = |taken: bool| {
            1 + usize::from(if taken {
                instruction.jt
            } else {
                instruction.jf
            })
        };
        pc += match instruction.code {
            // BPF_LD | BPF_W | BPF_ABS
            0x20 => {
                accumulator = call.word(k);
                1
            }
            // BPF_ALU | BPF_AND | BPF_K
            0x54 => {
                accumulator &= k;
                1
            }
            // BPF_JMP | BPF_JA
            0x05 => 1 + usize::try_from(k).unwrap(),
            // BPF_JMP | BPF_JEQ | BPF_K, JGT, JGE
            0x15 => jump(accumulator == k),
            0x25 => jump(accumulator > k),
            0x35 => jump(accumulator >= k),
            // BPF_RET | BPF_K
            0x06 => return k,
            code => panic!("an instruction this test doesn't know: {code:#x}"),
        };
    }
}

/// Arguments that meet what `allowed` asks.
fn good_args(arguments: Arguments) -> [u64; 6] {
    match arguments {
        Arguments::Any => [7, 8, 9, 10, 11, 12],
        Arguments::Descriptor(descriptor) => [descriptor, 0x1000, 64, 0, 0, 0],
        // What the allocator asks: read and write, private, anonymous, no file.
        Arguments::AnonymousData => [0, 1 << 20, 0x3, 0x22, u64::MAX, 0],
    }
}

const ARCHES: [TargetArch; 2] = [TargetArch::x86_64, TargetArch::aarch64];

#[test]
fn the_calls_allowed_pass_with_their_arguments_and_every_other_call_kills() {
    for arch in ARCHES {
        let program = program(arch, SeccompAction::KillProcess).unwrap();
        for allowed in ALLOWED {
            let call = Call::new(arch, allowed.number(arch), good_args(allowed.arguments));
            assert_eq!(run(&program, &call), ALLOW, "{arch:?} {}", allowed.name);
        }
        let allowed: Vec<i64> = ALLOWED.iter().map(|allowed| allowed.number(arch)).collect();
        for nr in 0..1024 {
            if allowed.contains(&nr) {
                continue;
            }
            for args in [[0; 6], [0, 1, 2, 3, 4, 5], [u64::MAX; 6]] {
                let call = Call::new(arch, nr, args);
                assert_eq!(run(&program, &call), KILL_PROCESS, "{arch:?} call {nr}");
            }
        }
    }
}

#[test]
fn the_calls_a_taken_over_worker_would_try_kill_it() {
    // open, openat, socket, connect, execve, execveat, clone, clone3, fork, vfork, mprotect,
    // ptrace, kill, rt_sigaction, getrandom, ioctl, prctl, seccomp, memfd_create.
    let x86_64 = [
        2, 257, 41, 42, 59, 322, 56, 435, 57, 58, 10, 101, 62, 13, 318, 16, 157, 317, 319,
    ];
    // openat, socket, connect, execve, execveat, clone, clone3, mprotect, ptrace, kill,
    // rt_sigaction, getrandom, ioctl, prctl, seccomp, memfd_create.
    let aarch64 = [
        56, 198, 203, 221, 281, 220, 435, 226, 117, 129, 134, 278, 29, 167, 277, 279,
    ];
    for (arch, numbers) in [
        (TargetArch::x86_64, &x86_64[..]),
        (TargetArch::aarch64, &aarch64[..]),
    ] {
        let program = program(arch, SeccompAction::KillProcess).unwrap();
        for &nr in numbers {
            let call = Call::new(arch, nr, [0; 6]);
            assert_eq!(run(&program, &call), KILL_PROCESS, "{arch:?} call {nr}");
        }
    }
}

#[test]
fn reads_and_writes_pass_on_their_pipes_only() {
    for arch in ARCHES {
        let program = program(arch, SeccompAction::KillProcess).unwrap();
        let read = ALLOWED
            .iter()
            .find(|allowed| allowed.name == "read")
            .unwrap();
        let write = ALLOWED
            .iter()
            .find(|allowed| allowed.name == "write")
            .unwrap();
        for (call, own) in [(read, REQUESTS), (write, ANSWERS)] {
            for descriptor in 0..8 {
                let verdict = run(
                    &program,
                    &Call::new(arch, call.number(arch), [descriptor, 0x1000, 64, 0, 0, 0]),
                );
                let expected = if descriptor == own {
                    ALLOW
                } else {
                    KILL_PROCESS
                };
                assert_eq!(verdict, expected, "{arch:?} {} on {descriptor}", call.name);
            }
        }
    }
}

#[test]
fn memory_that_runs_code_or_that_a_file_backs_kills() {
    for arch in ARCHES {
        let program = program(arch, SeccompAction::KillProcess).unwrap();
        let mmap = ALLOWED
            .iter()
            .find(|allowed| allowed.name == "mmap")
            .unwrap()
            .number(arch);
        // PROT_READ | PROT_WRITE = 3; MAP_PRIVATE = 2, MAP_SHARED = 1.
        for (prot, flags, descriptor, expected) in [
            (0x3, 0x2 | MAP_ANONYMOUS, u64::MAX, ALLOW),
            (0x0, 0x1 | MAP_ANONYMOUS, u64::MAX, ALLOW),
            (0x3 | PROT_EXEC, 0x2 | MAP_ANONYMOUS, u64::MAX, KILL_PROCESS),
            (PROT_EXEC, 0x2 | MAP_ANONYMOUS, u64::MAX, KILL_PROCESS),
            (0x3, 0x2, 3, KILL_PROCESS),
            (0x3, 0x1, 3, KILL_PROCESS),
            (0x1 | PROT_EXEC, 0x2, 3, KILL_PROCESS),
        ] {
            let call = Call::new(arch, mmap, [0, 4096, prot, flags, descriptor, 0]);
            assert_eq!(
                run(&program, &call),
                expected,
                "{arch:?} mmap prot {prot:#x} flags {flags:#x}"
            );
        }
    }
}

#[test]
fn a_call_of_another_architecture_or_of_the_x32_interface_kills() {
    let program = program(TargetArch::x86_64, SeccompAction::KillProcess).unwrap();
    for allowed in ALLOWED {
        let args = good_args(allowed.arguments);
        // The same number through the 32-bit interface of the processor.
        let mut call = Call::new(TargetArch::x86_64, allowed.x86_64, args);
        call.arch = AUDIT_I386;
        assert_eq!(run(&program, &call), KILL_PROCESS, "i386 {}", allowed.name);
        // The x32 interface: the same architecture, numbers with bit 30 set.
        let mut call = Call::new(TargetArch::x86_64, allowed.x86_64, args);
        call.nr |= 0x4000_0000;
        assert_eq!(run(&program, &call), KILL_PROCESS, "x32 {}", allowed.name);
        // The program of the other processor, given this one's calls.
        let call = Call::new(TargetArch::x86_64, allowed.x86_64, args);
        let other = program_for_aarch64();
        assert_eq!(
            run(&other, &call),
            KILL_PROCESS,
            "aarch64's filter, {}",
            allowed.name
        );
    }
}

fn program_for_aarch64() -> Vec<sock_filter> {
    program(TargetArch::aarch64, SeccompAction::KillProcess).unwrap()
}

/// The numbers `header` defines for the names of [`ALLOWED`], where the header is
/// installed: `#define __NR_<name> <number>`, or through `__NR3264_<name>`.
fn numbers_in(header: &str) -> Option<Vec<(&'static str, i64)>> {
    let text = std::fs::read_to_string(header).ok()?;
    let defined = |name: &str| -> Option<i64> {
        let wanted = [format!("__NR_{name}"), format!("__NR3264_{name}")];
        text.lines().find_map(|line| {
            let mut words = line.split_whitespace();
            let (Some("#define"), Some(defined), Some(value)) =
                (words.next(), words.next(), words.next())
            else {
                return None;
            };
            if wanted.iter().any(|wanted| wanted == defined) {
                value.parse().ok()
            } else {
                None
            }
        })
    };
    Some(
        ALLOWED
            .iter()
            .map(|allowed| (allowed.name, defined(allowed.name).unwrap_or(-1)))
            .collect(),
    )
}

#[test]
fn the_numbers_are_the_kernels() {
    let mut checked = 0;
    for header in [
        "/usr/include/asm/unistd_64.h",
        "/usr/include/x86_64-linux-gnu/asm/unistd_64.h",
    ] {
        if let Some(numbers) = numbers_in(header) {
            for (allowed, (name, number)) in ALLOWED.iter().zip(numbers) {
                assert_eq!(allowed.x86_64, number, "{name} in {header}");
            }
            checked += 1;
        }
    }
    // AArch64 has the generic numbers.
    if let Some(numbers) = numbers_in("/usr/include/asm-generic/unistd.h") {
        for (allowed, (name, number)) in ALLOWED.iter().zip(numbers) {
            assert_eq!(allowed.aarch64, number, "{name} in asm-generic/unistd.h");
        }
        checked += 1;
    }
    if checked == 0 {
        eprintln!("no header of the kernel installed here: the numbers are not checked");
    }
}
