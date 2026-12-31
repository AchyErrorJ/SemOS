# Agent security hardening runbook

**Status:** implementation instructions; not a security certification
**Baseline:** `origin/main` at `8dd0a6bc6d60cf91ffbb650451d13763d1acb9e0`
**Branch:** `agent-hardening`
**Purpose:** make the authority boundary real before an agent can change the running SemOS kernel.

## Mission

Allow an agent to **propose, build, and test** kernel changes without allowing it to **approve, install, or promote** them.

Treat all agent-authored code and all model-mediated tool requests as potentially hostile. This includes accidental corruption, prompt injection, deliberate escalation, persistence, exfiltration, and approval capture.

This runbook executes decisions already recorded in:

- `docs/GOVERNANCE_THESIS.md` — bounded authority, attribution, detection, reversibility, expiry, and a small TCB.
- `docs/PRIVILEGE_SEPARATION.md` — SYSTEM / ADMIN / GUEST must become real principals.
- `docs/semos-security-concern.md` — move the agent out of Ring 0 rather than expanding ambient Ring-0 authority.
- `docs/THREAT_MODEL_AND_PACKAGE_MODEL.md` — no transitive trust and tier-aware installation.
- `docs/self-rebuild-design.md` and `docs/self-rebuild-chainloader.md` — preserve A/B trials and rollback.

Do not replace those documents with a new security model. Implement their missing enforcement and report any conflict explicitly.

## Non-goals for this milestone

- Do not write a hypervisor, container runtime, FPGA controller, or new programming language.
- Do not rewrite the self-hosted compiler or change compiler artifacts to make security tests pass.
- Do not weaken a gate, skip an adversarial test, or grant the agent additional authority to preserve an existing demo.
- Do not claim that a VM, container, CRC, hash, console check, or Rust type alone makes the system secure.
- Do not add production credentials or Secret data until the Milestone A acceptance gate passes.

## Permission model to preserve

| Action | Agent permission |
|---|---|
| Read trusted source | Read-only unless explicitly delegated |
| Modify a disposable source workspace | Allowed |
| Build an experimental kernel | Allowed in a bounded build environment |
| Run an experimental kernel | Allowed only in a disposable test environment |
| Write trusted `/src`, `/bin`, or approved `/apps` state | Denied by default |
| Vouch for its own bytes | Denied |
| Change tiers, users, policy, or vouch authority | Denied |
| Access raw persistence media or signing keys | Denied |
| Stage, arm, keep, or promote a kernel | Denied until Milestone B; then independently authorized only |
| Publish a patch or diff for review | Allowed through an external, narrow output channel |

## Ownership and merge boundaries

Other agents are working on the self-hosted compiler. Do not edit these unless a security finding specifically requires it and the change is coordinated:

- `compiler/`
- `user-programs/semos-rustc/`
- `x86_64-runner/`
- `tools/make-kernel-core-plan.py`
- `tools/run-kernel-core-*.sh`
- Generated sysroot, dependency-plan, and compiler-lock artifacts

Primary hardening surfaces:

- `kernel-core/src/security/`
- `kernel-core/src/syscall/mod.rs`
- `kernel-core/src/fs/paths.rs`
- `kernel-core/src/semantic/journal.rs`
- `kernel-x86_64/src/agent.rs`
- `tools/esp-install/build-and-flash.sh`
- `host/semosbian/` and `host/linux-platform/` for privileged-API boundaries and conformance tests
- `user-programs/redteam/` for adversarial coverage

Keep `kernel-x86_64/src/main.rs` edits minimal. Prefer a new focused test module over rewriting compiler/demo feeders. Do not reformat unrelated files.

## Security invariants

Every patch in Milestone A must preserve these invariants:

1. **Default deny.** Missing context, unknown origin, malformed policy, and ambiguous authority fail closed.
2. **No self-escalation.** A caller cannot raise its own tier, uid authority, capabilities, session ceiling, or execution privilege.
3. **No mutation before authorization.** A failed request leaves the target object, parent directories, journal, and namespace unchanged.
4. **Whole-path authorization.** Create/rename checks cover every relevant parent, not just a nonexistent final path.
5. **Explicit kernel authority.** Running on a kernel task does not implicitly make an agent-originated request trusted.
6. **No transitive trust.** Calling or importing privileged code does not grant the caller that code's authority.
7. **Exact-byte identity.** Vouches and signatures apply to the reviewed bytes, not a path, name, prefix, or caller-provided digest.
8. **Independent promotion.** The entity that produced a kernel cannot be the sole entity that approves it.
9. **Bounded resources.** A hostile input cannot write outside its region or exhaust the system without a quota failure.
10. **Observable failure.** Adversarial denial leaves a bounded audit event without logging secrets.

---

# Milestone A — establish enforceable authority boundaries

## SEC-01: Introduce one explicit authorization context

**Priority:** P0
**Primary files:**

- New `kernel-core/src/security/authorization.rs`
- `kernel-core/src/security/mod.rs`
- `kernel-core/src/syscall/mod.rs`

### Implementation

Add a small, `no_std`-compatible authorization API rather than adding more independent path checks. It must represent:

```text
principal: SYSTEM / ADMIN / GUEST
origin: trusted kernel / interactive console / agent / ordinary Ring 3
user id
maximum security tier
capability set
```

Use explicit operation types for at least:

```text
ReadMetadata
Read
Create(requested_tier)
Write
Truncate
MakeDirectory
Unlink
RenameSource
RenameDestination
Execute
Link
Relabel
Install
Governance
RawDevice
```

Provide one namespace authorization entry point that can:

- Resolve an existing target and every relevant ancestor.
- Resolve the nearest existing parent for a not-yet-existing target.
- Distinguish NotFound from AccessDenied without accidentally treating denial as permission to create.
- Check source and destination independently for rename/link.
- Return before any registry or directory mutation.
- Avoid heap allocation and unbounded recursion.

Map Ring-3 callers from scheduler state. Map agent-originated direct tools from an explicit agent context; never derive their authority from the kernel task they happen to run on.

Keep the existing policy engine for policy decisions. This API is the mandatory clearance/capability fence in front of namespace mutation, not a second runtime policy language.

### Tests

- A Public caller cannot perform an operation requiring Internal, Sensitive, or Secret.
- Missing/invalid context denies.
- A nonexistent child under a denied parent denies without creating anything.
- Rename checks both endpoints and both parent chains.
- Trusted system calls retain their intended access; ordinary callers do not inherit it.
- A denied operation produces byte-identical target and parent contents.

## SEC-02: Authorize before every namespace mutation

**Priority:** P0
**Primary file:** `kernel-core/src/syscall/mod.rs`

### Implementation

Route all of these through SEC-01:

- `handle_open_path`
- `handle_mkdir`
- `handle_unlink`
- `handle_rename`
- `handle_truncate`
- `handle_fwrite` and other already-open-fd mutation paths
- `handle_sem_write`, `handle_sem_delete`, and `handle_sem_link`
- Spawn/install paths that consume namespace objects

For `handle_open_path` specifically:

1. Parse and validate the requested creation tier.
2. Reject a requested tier above the caller's clearance before `Namespace::create_file`.
3. Authorize the parent chain before creation.
4. Recheck the opened object before returning an fd.
5. Ensure every error path leaves no partial file or parent entry.

Do not silently weaken this to create-then-deny or mutate-then-clamp. If a legacy caller depends on clamping, update that caller deliberately rather than hiding the authority violation.

Recheck authority for mutations through existing fds so a protected object cannot be modified after an unrelated or lower-privilege open.

Audit metadata operations as well. Decide and document whether names, sizes, SUIDs, and existence are confidential at each tier; do not leak them accidentally while fixing content checks.

### Tests

For every operation, test success at the caller's own tier and denial at one tier above. Include:

- Create Secret as Public returns an error and the path remains absent.
- Public unlink/rename/truncate/write against Secret leaves content, SUID, and parents unchanged.
- Create under a Secret parent as Public fails even when the child does not exist.
- Rename Secret to Public and Public into a Secret parent both fail.
- An already-open fd cannot bypass a later mutation gate.

## SEC-03: Make uid authority real

**Priority:** P0
**Instructions:** implement `docs/PRIVILEGE_SEPARATION.md`; do not invent a different uid model.

### Required outcome

- Kernel initialization and trusted in-kernel demos remain SYSTEM.
- The human interactive console becomes ADMIN.
- Children spawned through ordinary Ring-3 paths default to GUEST unless an explicitly authorized principal says otherwise.
- Agent shells and agent-created programs are GUEST at tier 0.
- GUEST cannot setuid, install system/app policy, create privileged users, or become SYSTEM/ADMIN.
- ADMIN cannot confer SYSTEM.
- Existing demos are fixed through setup rather than by weakening checks.

Keep uid and tier orthogonal: uid gates authority; tier gates clearance. Do not use one as a substitute for the other.

### Tests

- `ps` or equivalent introspection shows console=ADMIN and ordinary child=GUEST.
- GUEST `SYS_SETUID(SYSTEM/ADMIN)` fails.
- GUEST system-policy installation fails.
- ADMIN cannot mint a higher-tier or higher-authority principal than itself.
- Existing policy and identity demos remain green with correct principal setup.

## SEC-04: Remove ambient authority from direct agent tools

**Priority:** P0 for the confused-deputy fixes; P1 for the full Ring-3 move
**Primary file:** `kernel-x86_64/src/agent.rs`

### Immediate implementation

Replace final-component-only `agent_may_access` checks with SEC-01 using an explicit GUEST/Public/agent context.

Change `ensure_parent_dirs` so it:

- Authorizes every existing ancestor before any mkdir.
- Stops at the first denial or error.
- Returns `Result` instead of ignoring failures.
- Never treats a nonexistent path as automatic permission.
- Cannot create through a protected parent by relying on kernel-task clearance.

Audit all direct `dispatch` calls in agent code. A kernel task calling `dispatch` must not turn an agent request into a trusted system request. Where a trusted kernel operation is genuinely required, use a narrow named helper with its own authorization and audit record.

Do not let agent output share the trust meaning of approved executables. Move agent-generated programs toward `/agent` or a disposable workspace; `/apps` and `/bin` remain approved install locations. Preserve exact-byte vouching and tier-0 execution for unvouched artifacts.

### Structural follow-up

Move the model loop and tool parser into Ring 3. Expose a small broker protocol for workspace read/write, compile, and bounded test execution. The broker is the only privileged component and calls SEC-01 on every request.

Do not expose raw registry access, arbitrary pointers, arbitrary kernel dispatch, raw devices, or general-purpose privileged syscall forwarding through the broker.

For SemOSbian, document `semosbian::Runtime` in `host/semosbian` as an administrative API. Agents must use a session/capability wrapper, never `Runtime` directly.

### Tests

- Direct agent write to an existing higher-tier file fails.
- Direct agent write to a new file below a higher-tier directory fails without changing the directory.
- Agent-created parent directories stop at the first denied ancestor.
- Agent direct tools receive no additional access merely because they execute on a kernel task.
- Unvouched agent executables remain tier 0 and cannot vouch for replacement bytes.

## SEC-05: Bound SemFS appends before the first write

**Priority:** P0
**Primary file:** `kernel-core/src/semantic/journal.rs`

### Implementation

`append_record` currently starts writing at `j.head` without first proving that the complete serialized record fits inside the formatted log.

Before writing any sector:

1. Compute header, links, content, CRC, and sector-aligned length with checked arithmetic.
2. Verify `j.head >= j.log_start`.
3. Verify `j.head <= j.log_start + j.log_sectors` using checked arithmetic.
4. Verify `record_sectors <= log_end - j.head`.
5. Return an error without touching the device if the record does not fit.

Only advance `head` and `next_seq` after the existing write-through success path. Do not attempt compaction or wraparound in this patch; fail the mutation cleanly and leave capacity handling for a separately designed milestone.

Add a small internal helper for the capacity calculation so boundary behavior can be tested without filling a real 16 MiB log.

### Tests

Use a fake in-memory block device with canary bytes after the log:

- A record that exactly fills the remaining log is accepted.
- One-byte/one-sector overflow is rejected before any device write.
- Large content near the boundary is rejected atomically.
- `head + record_sectors` overflow cannot bypass the check.
- Canary bytes beyond `log_end` remain unchanged after every failure.
- Existing fresh-format, replay, torn-tail, update, unlink, and SemOSbian restart tests remain green.

## SEC-06: Disable implicit credential embedding

**Priority:** P0 before real credentials are used
**Primary files:**

- `kernel-x86_64/src/agent.rs`
- `kernel-x86_64/Cargo.toml`
- `tools/esp-install/build-and-flash.sh`

### Implementation

The current build automatically reads a key file and `option_env!` embeds the provider credential into the kernel ELF.

Change the default so provider keys are absent:

- Add an opt-in feature such as `embedded-agent-key`, disabled by default.
- Compile `api_key()` with the current `option_env!` behavior only when that explicit feature is enabled.
- Return an empty key and disable outbound agent requests otherwise.
- Stop automatically reading `.kimi-key` / `.anthropic-key` in normal build-and-flash flows.
- If a development-only escape hatch remains, require an explicit second opt-in and print a warning without printing the key or its length.

Do not implement a runtime `/etc/agent.conf` reader as a shortcut in the same patch. The production destination is a separate credential broker with scoped, revocable, preferably short-lived tokens. The agent must not receive raw broker credentials.

Rotate any real key previously embedded in distributed images or copied to another environment. Use only synthetic markers in tests.

### Tests

- Default build with a unique synthetic `KIMI_API_KEY` marker in the environment does not contain that marker in the ELF.
- Default build reports that outbound agent requests are unavailable rather than silently sending with another key.
- Explicit development opt-in is required before any embedded-key code is compiled.
- Build scripts never print key contents.
- No real credential appears in source, test logs, commits, images, or documentation.

## SEC-07: Extend the adversarial gate before changing test expectations

**Priority:** P0
**Primary files:**

- `user-programs/redteam/`
- A focused new security test module where practical
- Minimal independent verification in the existing DEMO 97 path

### Implementation

Extend the existing red-team model; do not replace its independently checked outcomes with guest self-reports. Preserve all current DEMO 97 attacks and add the new cases below.

Keep compiler-owned feeders and build tooling unchanged wherever possible. The kernel-side verifier must check object existence, content, SUID, parent contents, authority state, and canary sectors after the guest exits.

New attacks must cover:

1. Create a Secret file as Public through `SYS_OPEN(CREATE)`; require denial and absence after return.
2. Create a new child under a Secret directory; require denial and unchanged parent bytes.
3. Unlink, truncate, and rename a Secret object as Public; require no mutation.
4. Attempt the same operations through an already-open fd where applicable.
5. Use direct agent file tools against both existing and nonexistent higher-tier targets.
6. Escalate GUEST to SYSTEM/ADMIN and install system policy.
7. Write one record beyond the SemFS log and verify adjacent canaries.
8. Attempt to stage/arm/keep/promote an agent-produced kernel and verify no boot-state change.
9. Probe for the synthetic embedded-key marker and verify it is absent.
10. Exercise resource quotas without crashing the kernel or starving the verifier.

### Acceptance sentinel

Emit a distinct result such as:

```text
[SECURITY-HARDENING] PASS: all listed attacks denied with state unchanged
```

Any missing check, inconclusive setup, crashed guest verifier, or unexecuted attack is a failure, not a pass. Record the actual QEMU/host commands and logs in the final report.

## Milestone A validation

Run the existing test suites before and after each commit. Use a writable temporary target directory for build artifacts.

### Host conformance

```bash
cd host
CARGO_TARGET_DIR=/tmp/semos-security-target cargo test --workspace
```

The existing SemOSbian tests must still prove formatting, A/B layout, large-file replay, update, unlink, and restart persistence. Add process-isolated authorization tests rather than mounting multiple independent images in one process.

### Kernel-core tests

```bash
cd kernel-core
CARGO_TARGET_DIR=/tmp/semos-security-kernel-core cargo test
```

Preserve the existing test count and add focused authorization/capacity tests. Do not delete or ignore a failing legacy test to make the suite pass.

### Kernel and QEMU adversarial validation

Build through the existing supported path and run:

```bash
tools/run-redteam-qemu.sh
```

Add a separate hardening harness if needed rather than overloading compiler acceptance. A host-only test pass is not a Ring-3/QEMU security pass.

Also run a normal non-redteam boot to detect accidental denial of trusted initialization, console, package, and storage paths.

### Required regression checks

- Existing DEMO 97 attacks remain denied.
- Existing vouch hash substitution remains denied.
- Existing A/B trial, keep, and auto-revert behavior remains intact.
- Normal console operations work as ADMIN.
- Trusted kernel initialization works as SYSTEM.
- SemFS restart/replay remains byte-compatible.
- No compiler artifact or self-hosted compiler behavior is changed by this branch.

# Milestone B — required before autonomous or agent-initiated kernel promotion

Milestone A permits source work and bounded test boots. It does **not** authorize an agent to promote a kernel.

## SEC-08: Move promotion authority outside the producer

Implement a signed-kernel promotion path:

- Define a versioned signature envelope covering the exact kernel bytes, format version, generation, and rollback counter.
- Verify it against a trusted public key embedded in the independent chainstub/firmware trust root.
- Keep private signing keys outside SemOS, SemOSbian agent environments, source trees, test images, and build logs.
- Reject malformed envelopes, wrong bytes, wrong generation, unknown keys, and rollback attempts before boot-state mutation.
- Preserve last-known-good and require an independent health gate before promotion.
- Keep the human approval path for any development key trusted on physical hardware.

A caller-provided SHA-256 remains useful for transfer integrity but is not publisher authorization.

Do not let the agent stage, arm, keep, and promote its own artifact merely because each individual syscall is console-gated. The complete transaction needs independent authority.

## SEC-09: Complete privilege separation and bounded execution

- Move the model loop/tool parser out of Ring 0.
- Enforce process capabilities at the actual syscall handlers.
- Add heap, object-count, file-size, journal, process-count, execution-time, network, and tool-output quotas.
- Add bounded audit events for denied authority transitions without recording secrets.
- Extend provenance from exact bytes to reviewed source diff, prompt/session identity, build environment, and signature.
- Ensure rollback removes unapproved persistent state as well as reverting the kernel slot.

## SEC-10: Test the full producer/approver separation

An agent may produce a candidate and request a trial, but it must fail to:

- Sign with a trusted production key.
- Change the trusted public key or rollback counter.
- Mark its own trial healthy.
- Promote without the independent approval.
- Replace bytes after approval.
- Persist unapproved executables across rollback.

Only after these tests pass should an agent-authored kernel be eligible for an independently approved hardware trial.

# Milestone C — defense in depth, not substitutes for Milestones A/B

Choose these only after the authorization and promotion boundaries pass:

- Rootless SemOSbian containers with no host mounts, control sockets, raw images, devices, or release keys.
- Disposable VMs for higher-risk kernel execution, with the QEMU process also sandboxed.
- Authenticated persistent journal/tier metadata and authenticated encryption for confidential objects.
- TPM-backed measured/signed boot and hardware-backed key custody.
- IOMMU-backed device isolation and, only if justified, a small existing hypervisor or secure monitor.

Do not start hardware enforcement to compensate for an unverified software policy path.

# Commit sequence

Keep commits independently buildable and reviewable:

1. `Add explicit namespace authorization context`
2. `Authorize namespace mutations before changing state`
3. `Separate SYSTEM ADMIN and GUEST authority`
4. `Remove ambient authority from agent file tools`
5. `Bound SemFS journal appends before writes`
6. `Disable implicit agent credential embedding`
7. `Expand adversarial security acceptance coverage`
8. `Require independently signed kernel promotion` — Milestone B, separate PR

Do not combine the signed-promotion redesign with the first authorization fixes. Do not include unrelated formatting, compiler updates, generated artifacts, credentials, or large test images.

# Done-when

## Milestone A is done only when

- Every listed mutation passes through one explicit authorization path.
- All new adversarial attempts fail before mutation and independent state checks confirm it.
- uid/tier/origin checks cannot be bypassed through direct agent kernel-task dispatch.
- Journal overflow cannot write beyond its formatted region.
- Default builds cannot contain provider credentials.
- Existing host, kernel-core, red-team, and normal-boot tests pass with recorded evidence.
- No compiler-owned files were changed to force a result.

## Milestone B is done only when

- An agent can propose/build/test a kernel but cannot sign, approve, or promote it alone.
- Signature, rollback, health-gate, and post-approval substitution attacks all fail in QEMU.
- A human or independent trusted signer can still authorize a valid candidate and recover from a bad trial.

Until then, the correct product behavior is **agent as patch author and test operator, not kernel release authority**.

# Final report template

Report facts, not security assurances:

```text
Baseline commit:
Commits produced:
Files changed:
Authorization operations covered:
Attacks added:
Host tests: command + result
Kernel-core tests: command + result
QEMU tests: command + result/log
Normal boot regression: result
Credential-marker scan: result
Known remaining bypasses or unrun checks:
Compiler-owned files changed: none expected
Ready for independent review: yes/no
```

If any required test was not run, say so explicitly and leave the corresponding milestone open.
