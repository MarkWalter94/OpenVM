# R6-07 — Guest checks: Windows 10 x86 reset under WHPX, snapshots on real guests, Vista install speed

- Execution date (UTC): 2026-10-15
- Executed by: development agent on the project host
- Roadmap step: section 12, R6 (verification of real guests)
- Related documents: `R6-01b-vmware-import-real.md` (§Run 5, item 8), `R2c-01-windows-guest-profiles.md` (Vista Setup reboot), `R6-03-user-snapshots.md` (items 10–11), ADR-0011, ADR-0027, ADR-0030, ADR-0032
- Overall outcome: in progress

## Environment

| Item | Value |
| --- | --- |
| Host | Intel Core i7-12800HX (24 logical processors), 31.6 GiB RAM, Windows 11 Pro 10.0.26200 |
| Accelerator | WHPX |
| QEMU | 11.1.0, `lab/qemu/qemu-11.1.0` (ADR-0010): `qemu-system-x86_64.exe` SHA-256 `47d57a6072e0bb3bd98f87926eb129eb1736dfe818c67b3b81ef7ce4edd0b3cd` (as in `R2c-01`) |
| Firmware | SeaBIOS `share/bios-256k.bin` (rel-1.17.0), SHA-256 `ae6f6aa973aaccc143f57aa960fb035fd9de4daee4ad0cd713322f8c259e7650` |
| Guests / media | VMCR2011 (Windows 10 x86, it-IT) converted disk `lab/vms/nvme-exp/vmcr2011.qcow2` (from `R6-01b` §Run 5; never written: every boot here uses a fresh QCOW2 overlay); Windows Vista Ultimate SP2 x86 it-IT ISO (2020-01 image, build 6003), SHA-256 `40333fff1f2b953e092c5b96c01eb7f15ca90275231183b60f9c4a577ffe84aa` |
| Load | one guest VM at a time, `BelowNormal` priority, at most 4 vCPU / 4 GiB; another agent ran a small Linux guest and builds in parallel on the same host (timings carry that noise) |
| Scratch | `E:\OpenVM\lab\verify` (scripts in `scripts/`, evidence of the three tasks in `t1/`, `t2/`, `t3/`) |

## Task 1 — VMCR2011 (Windows 10 x86) resets under WHPX

### Procedure

`scripts/run.ps1` starts QEMU with the imported-VM hardware of `R6-01b` §Run 5 (q35, SeaBIOS, AHCI `ide-hd` on `ide.2`, VGA, xHCI tablet, 4 vCPU, 4096 MiB, `Skylake-Client-v4`; variants override one item) on a **fresh overlay** of the converted VMCR2011 disk, and `scripts/watch.mjs` follows QMP: a screendump every 2–4 s (PNG kept when the frame changes), every event timestamped, a screendump at every `RESET`/`STOP`/`SHUTDOWN`, `query-status` after a stop. With `Recover` set, the watcher applies the product's vCPU fault policy by hand (`system_reset`, then `cont`, as `qemu-backend/src/vcpu_fault.rs::reset_and_resume`). Evidence: `lab/verify/t1/<tag>-*.png`, `<tag>-watch.log`, `<tag>-stderr.txt`, `<tag>-cmdline.txt`.

### Results

| # | Run | What happened | Evidence |
| --- | --- | --- | --- |
| E1 | baseline hardware, `-action reboot=shutdown,shutdown=pause` (the guest reboot pauses the VM instead of resetting it), then QEMU **started again** on the same overlay (a cold restart) | boot 1: Windows logo and **"Fase preliminare"** (*Getting ready*: Windows configuring itself for the new hardware), then at 34 s the guest **requests a reboot itself** (`SHUTDOWN guest=true reason=guest-reset`); no stop error screen on the frame taken at that instant. Boot 2 (new QEMU process, same disk): **Windows 10 lock screen at 18 s** (1024x768, 3368 colours), stable until the end of the 420 s window | `e1-b1-0035s-stop.png`, `e1-b2-0018s.png`, `e1-b2-0045s.png` |
| C1 | E1 repeated on another fresh overlay | guest reboot at 33 s, cold restart, **lock screen at 16 s** — reproduced | `c1-cold-b1-*`, `c1-cold-b2-0016s.png` |
| V0 | baseline, default reboot action (in-place reset, as the product runs it) | guest reset at 56 s → `WHPX: Unexpected VP exit code 4` on every vCPU → run state **`paused`** (not `internal-error`). `system_reset` + `cont` (product policy): the vCPUs fault again at once (`STOP`); after the second attempt QEMU exited | `v0-base-*` |
| V1 | `-smp 1` | the same fault at 37 s; after `system_reset` + `cont` SeaBIOS prints its banner and hangs (cursor only) until the end of the 180 s window | `v1-smp1-0096s.png` |
| V2 | `Skylake-Client-v4,-xsaves,-xsavec` | the same fault (9 × exit code 4) | `v2-noxsaves-*` |
| V6 | `Skylake-Client-v4,-xsave` (no XSAVE at all: the `failed to get xsave state` lines disappear) | the same fault | `v6-noxsave-*` |
| V3 | `Nehalem` (no XSAVE, no x2APIC) | the same fault | `v3-nehalem-*` |
| V5 | i440fx, PIIX IDE | the same fault (at 102 s: slower boot on IDE) | `v5-i440fx-*` |
| V4 | `kernel-irqchip=off` | Windows hangs on the logo from 28 s (no progress indicator) to the end of the 180 s window: worse, not usable | `v4-irqoff-0028s.png` |
| C2 | the configured guest (overlay of E1, boots to the lock screen), **host** `system_reset` at 60 s | the same fault: a reset requested by the host fails the same way | `c2-hostreset60-*` |
| C3 | as C2, host `system_reset` at 4 s (Windows loader on screen) | the same fault | `c3-hostreset4-*` |
| C4 | **no guest OS** (blank disk, SeaBIOS "no bootable device"), host `system_reset` at 8 s | exit code 4, then QEMU itself ends (exit code 3, `failed to decode instruction`) | `c4-seabios-reset-*` |
| C5 | no guest OS, **OVMF**, host `system_reset` at 15 s | the same fault (6 × exit code 4), `paused` | `c5-ovmf-reset-*` |
| C6 | no guest OS, SeaBIOS, `-cpu qemu64` | the same fault | `c6-qemu64-reset-*` |
| C7 | no guest OS, SeaBIOS, `-cpu Westmere` (no AVX, no XSAVE) | the same fault | `c7-westmere-reset-*` |
| C8 | no guest OS, SeaBIOS, `Skylake-Client-v4,-xsave,-xsavec,-xsaves,-xsaveopt,-avx,-avx2` | the same fault | `c8-noxsaveall-reset-*` |

### Findings

1. **The VMCR2011 "reset in early boot" is a normal guest reboot**: after the hardware change of the import, Windows 10 configures itself ("Fase preliminare") and restarts once. It is not a stop error (no stop screen on the frame taken at the reset request; the boot after a cold restart goes straight to the lock screen, twice).
2. **Any machine reset fails under WHPX with QEMU 11.1.0 on this host**, whatever the guest, the firmware (SeaBIOS, OVMF), the CPU model (`Skylake-Client-v4` with or without XSAVE/XSAVEC/XSAVES/XSAVEOPT/AVX, `Nehalem`, `Westmere`, `qemu64`; the `failed to get xsave state` lines go away without XSAVE, the fault does not), the vCPU count, the machine (q35, i440fx), or who asks (guest or QMP `system_reset`): the vCPUs leave WHPX with exit code 4 right after the reset. `kernel-irqchip=off` is not a way out (Windows 10 hangs at the logo). The Vista Setup "triple fault at the first reboot" of `R2c-01` is the same reset failure, not a Vista problem.
3. **The product's vCPU fault auto-reset does not fire and would not help**: under real QEMU 11.1.0 the run state after exit code 4 is `paused`, not `internal-error` as `vcpu_fault.rs` assumes (verified there only with the synthetic QMP server), so `handle_fault` returns without acting; and `system_reset` + `cont` faults again immediately (V0, V2, V3, V5, C2–C6).
4. **What works is a cold restart**: QEMU started with `-action reboot=shutdown` ends the run on the guest's reboot request (`SHUTDOWN guest=true reason=guest-reset`), and a new QEMU process on the same disk boots normally (E1, C1: Windows 10 lock screen).

### Proposed product change (not implemented)

Not small, so not implemented in this branch:

- `qemu-backend` command line: `-action reboot=shutdown` for every run under WHPX (the guest's reboot ends the process instead of an in-place reset).
- `qemu-backend` `run.rs`: classify the exit after `SHUTDOWN {guest: true, reason: "guest-reset"}` as a new `ExitCause::GuestReboot` (today it is `GuestShutdown`, a clean power-off).
- `lightvm-service` backend adapter: on `GuestReboot`, start a new run of the same VM with the same launch specification and the catalog/media guards kept (the VM stays *running* for the core and the UI; the console reconnects), with a rate limit (for example 3 reboots within 2 minutes, then stop and tell the user) and an audit event per cold restart.
- `vcpu_fault.rs`: treat `paused` after `WHPX: Unexpected VP exit code 4` (a `STOP` the service did not request) as the fault state, and replace `system_reset` + `cont` by the same cold restart; its documentation and the synthetic test of `R2c-01` must follow the real QEMU behaviour.
- Without this change every reboot of every guest under WHPX (Windows installers, Windows updates, the first boot of an imported Windows VM, a Linux `reboot`) leaves the VM paused: the hardware of the Windows 10 x86 import itself needs no change (the AHCI mapping of ADR-0030 boots it).

Not verified: the Windows 10 desktop after a logon (no credentials: the lock screen is the session entry); the VMCR2011 import through the product (item 8 of `R6-01b` stays open until the cold restart exists); a QEMU build other than 11.1.0 or another host.

## Task 2 — User snapshots on real guests (ADR-0032, `R6-03` items 10–11)

### Procedure

New ignored test `crates/lightvm-service/tests/user_snapshots_real.rs` (this branch), modelled on `vmware_import_real.rs`: the real service with the real QEMU backend and SQLite catalog, every step through the IPC as the UI does it. For each VMware VM: source folder hashed, `ImportVmware` (real `qemu-img`, the storage helper for the Vista LSI Logic disk), source hashed again, resources capped to 4 vCPU / 4096 MiB with `UpdateVm`, then: `TakeSnapshot` A (VM never started), start, session entry on the RFB console, `TakeSnapshot` B **while running**, stop; `RevertSnapshot` A, start, session entry, stop; `RevertSnapshot` B, start, session entry, stop; `DeleteSnapshot` A, `ListSnapshots`. `qemu-img check` of the VM's disk after every step with the VM off; the test fails on any unclean check, missing session entry, unchanged source mismatch or orphan process.

```text
set LIGHTVM_E2E_QEMU_DIR=E:\OpenVM\lab\qemu\qemu-11.1.0
set LIGHTVM_E2E_HELPER_DIR=E:\OpenVM\lab\storage-helper\out
set LIGHTVM_E2E_VMX=D:\VM\Mint\Mint.vmx;D:\CerantolaVM\Windows Vista-VS2010.vmx
set LIGHTVM_SNAP_EVIDENCE_DIR=E:\OpenVM\lab\verify\t2\evidence
cargo test --locked --config "profile.dev.package.'*'.opt-level=3" -p lightvm-service --test user_snapshots_real -- --ignored --nocapture
```

(The dependency optimisation only speeds up the SHA-256 of the source folders: a first run with unoptimised `sha2` hashed at 26 MB/s and was stopped before any VM operation.) Result: `test result: ok. 1 passed` in 1334 s; records in `lab/verify/t2/evidence/snapshots-real-results.txt`, frames in the same folder.

### Results

| Step | Linux Mint (`D:\VM\Mint`, 14-level chain, virtio, BIOS) | Windows Vista Business x86 (`D:\CerantolaVM`, LSI Logic → AHCI with the storage helper, BIOS) |
| --- | --- | --- |
| Source folder unchanged (SHA-256 of every file before/after) | yes (30 files) | yes (19 files) |
| Import | 120 s; 8 vCPU / 16 GiB from the VMX, capped to 4 / 4096 | 104 s; 2 vCPU / 2048 MiB; driver enabled by the helper |
| Take A, VM off | 0.82 s (clean, no thumbnail) | 0.78 s |
| Boot 1 → session entry | desktop 76 s after start | the session (activation dialog of the moved copy, as in `R6-01b` item 6) 90 s after start |
| Take B, running | 1.88 s (crash-consistent, thumbnail kept) | 0.84 s |
| Stop | 63 s (the guest did not answer the ACPI power button within 60 s: quit escalation, as the product's stop policy of the test) | 62 s (same) |
| Revert A | 1.46 s | 1.48 s |
| Boot after A → session entry | desktop 46 s after start | activation dialog 83 s after start |
| Revert B | 1.71 s | 1.79 s |
| Boot after B (power-cut state) → session entry | desktop 51 s after start (the keyring prompt of the autologin) | **Windows Error Recovery** menu ("Windows non è stato arrestato correttamente", default *Avvia Windows normalmente* chosen by its timer), then the Vista welcome screen with the logon in progress, 118 s after start |
| Delete A | 0.95 s; tree = [B], "you are here" = B | 1.03 s; tree = [B], "you are here" = B |
| `qemu-img check` after each of the 8 steps | no errors, every time; the internal snapshot table follows the operations (A, A+B, …, B) | no errors, every time; same |

### Findings

- **Item 10 of `R6-03` (real guests reverted to an earlier snapshot boot normally): verified** for a Linux guest (Mint) and a Windows guest (Vista x86), both for the snapshot taken off and for the one taken while running.
- The running snapshot is crash-consistent as documented: Vista's boot after the revert to B shows the unclean-shutdown recovery menu, which proceeds on its own; Mint showed nothing (journal replay is silent). Nothing in the guests proves which disk state was restored (no credentials to write a marker): the restore of the data is proven by the marker test of `R6-03` item 8–9; here the guests boot from each restored state.
- Item 11 (running take with the guest file systems flushed by LightVM Tools) stays **not executed**: the Tools are not implemented (ADR-0031).
- Every orderly stop took ~60 s: neither guest shut down on the ACPI power button within the 60 s of the test's stop policy (Mint asks the logged-in user; Vista showed the activation dialog). The stop then escalated to `quit`. Not a snapshot matter; it is recorded because the snapshot taken after such a stop is not "clean" for a baseline.
