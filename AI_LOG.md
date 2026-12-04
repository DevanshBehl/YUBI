# AI_LOG

Every time AI-generated code turned out wrong: what it generated, the symptom,
the diagnosis and the fix (spec §11).

## 1. Dockerfile let rustup act on `rust-toolchain.toml` inside the build (M1)

- **Generated:** the builder stage did `COPY ... rust-toolchain.toml` and then
  `cargo build --release --locked` on the pinned `rust:1.98.0-slim-trixie` image.
- **Symptom:** the first cold `make run` took 66 s. The build log showed
  `info: syncing channel updates for 1.98.0` and `info: downloading component clippy`
  before any crate was fetched.
- **Diagnosis:** the image already has 1.98.0, but the toolchain file asks for the
  `clippy` and `rustfmt` components, so rustup downloaded them on every cold build.
  That cost about 15 s that the release binary never uses, out of a 3-minute budget.
- **Fix:** `ENV RUSTUP_TOOLCHAIN=1.98.0` makes cargo use the image's toolchain
  directly. A `RUN` guard compares `rust-toolchain.toml`'s channel with
  `rustc --version` and fails the build on mismatch, so the two pins can't drift.
  Cold `make run` went from 66 s to 34 s. The guard was checked by feeding it a
  1.97.0 channel, and it fails as intended.

## 2. Dockerfile pulled an unpinned BuildKit frontend (M1 review)

- **Generated:** the Dockerfile began with `# syntax=docker/dockerfile:1`.
- **Symptom:** re-timing the cold build for the M1 review (base images removed,
  builder cache pruned), the log showed `resolve image config for
  docker-image://docker.io/docker/dockerfile:1` and a 14 MB image fetch before
  anything else: 25.7 s of a 60 s no-cache `make run`.
- **Diagnosis:** the directive makes BuildKit pull a frontend image by a floating
  tag, so the build depended on an image that was neither pinned nor needed. The
  Dockerfile uses no syntax beyond what Docker's built-in frontend parses. This
  broke the "everything pinned" rule and added a network round-trip to every
  cold build.
- **Fix:** removed the directive. The no-cache `make run` went from 60 s to
  22 s, and the build log no longer mentions `dockerfile:1`.

## 3. Engine property suite did not encode `Replace` atomicity (M2)

- **Generated:** the per-command checker for `Replace` accepted any event list
  that started with `Cancelled { reason: Replaced }` and ended in a valid
  placement disposition, and `Rejected` counts as one.
- **Symptom:** mutation testing. Deleting the engine's STP first-contact check
  in `replace` (so the original is cancelled and the new order is then rejected
  for self-trade) left all four property tests green. Only the hand-written
  `b7_replace_stp_is_checked_before_cancelling` unit test failed.
- **Diagnosis:** "a rejected Replace leaves the original untouched" was only
  checked when the *first* event was `Rejected`. The B7 failure mode is
  different: the original is cancelled and *then* the new order is rejected.
  The property never forbade that sequence.
- **Fix:** after `Cancelled { Replaced }`, the property now requires that the
  new order's disposition is not `Rejected`. The same mutant now fails five
  tests, including `invariants_hold_under_random_streams`. Of the other planted
  mutants, fill-at-taker-price and LIFO queueing were already caught. A third
  (FOK overcounting) survives, but it is equivalent: the dry run stops once
  `fillable >= qty`, so it cannot change the result.
