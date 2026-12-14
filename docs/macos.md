# A Mac as a helper

Supported, but untested on real hardware: the maintainer has no such machine. The
release workflow tests macOS on GitHub's runners before publishing; pushes and pull
requests are not tested there.

goway's remote script uses GNU tools. On a Mac it puts Homebrew's copies
first on its own PATH (`/opt/homebrew` and `/usr/local`), so nothing about
your shell setup matters. Install them once, without sudo:

    brew install coreutils findutils gnu-sed gnu-tar grep util-linux flock

`goway doctor HOST --fix` does exactly that (and `xcode-select --install`
for the compiler is the one step it can only explain). Without Homebrew,
doctor says so and points at https://brew.sh.

What differs from Linux:

- load comes from `sysctl vm.loadavg`, cores from `hw.ncpu`, RAM from
  `hw.memsize` and `vm_stat`; the arch is reported as `aarch64` for Apple
  Silicon, like Linux; `--needs os=darwin` selects Macs.
- the script runs under the system bash 3.2.
- lock files are checked for being replaced with perl's `fstat` (macOS has
  no `/proc/self/fd`).
- GPU, CPU-flag and KVM facts are not probed.

No test runs on a Mac, so a change can break it unnoticed. The PowerShell
contract tests (`remote_ps1`) cannot run there at all: a Mac has no
PowerShell. Tests that assume Linux facts derive them from the host (`os`,
the config directory), so `cargo nextest run` is meant to work on a Mac too.

Things a Mac helper needed that Linux did not:

- goway runs helper calls from several threads at once. Rust creates a
  pipe and marks it close-on-exec in two steps on macOS, so a child started
  by another thread in between inherited the pipe, and a call's answer then
  waited for an unrelated job to exit (the copy-verification verdict and
  nested runs stalled for minutes). All such spawns now go through one lock
  (`spawn.rs`). That has to be every spawn, not just the ones that capture
  output: an unlocked fork (the run's lifeline call was one) can carry
  another thread's half-made pipe into a child that lives as long as the
  run, and the reader of that pipe then waits for the run, which may be
  waiting for the reader. A unit test fails if production code spawns
  without the lock.
- bash 3.2 mishandles `IFS=$'\001'` in `read`, which broke the detection of
  dependency directories to keep in a slot; the script splits on `\037`.
- test binaries are Mach-O, not ELF: framework detection accepts both.
- the core count comes from `sysctl -n hw.ncpu`.
- goway's config directory is `~/Library/Application Support/goway` here
  (not `~/.config/goway`) unless `GOWAY_CONFIG_DIR` is set.
- Apple's `make` (3.81) compares whole seconds, so two builds inside one
  second can look equal; use `gmake` or Ninja for fast edit-build loops.

Report anything else you hit.

## Hangs and timeouts in CI

A hung test must not hold a runner for hours. `.config/nextest.toml` marks
every test SLOW after 60 seconds and kills it after five of those periods
(ten for the shard, CMake and footprint suites, which do real work). Every
CI job also has a `timeout-minutes` limit.
