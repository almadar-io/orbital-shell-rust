# Changelog

## Unreleased

- Carries the orb 19.5 kernel: owner kernels per core with message passing (P-057), session expiry for sessions without a stream, and a reopened live stream resumes after the last frame the client saw.
- Native GPU UI: Rasm canvas scenes are built per drawable, so scrolling and repaints redraw only what changed.
- Declares the IR it accepts (`orbProgram.ir`, IR 2, the IR orb 19.5 emits), so an `orb update` that checks it installs the shell only for a matching orb.
- `@almadar/orb-desktop` ships at the same version.
