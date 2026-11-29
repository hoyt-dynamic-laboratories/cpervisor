# TODO

Outstanding engineering work as of the 0.3.14 release.

## Reliability
- Validate provider termination reasons before accepting completed generations or dispatching tool calls.
- Ensure subprocess timeout enforcement and bounded cleanup when detached descendants retain output pipes.

## Security
- Enforce restrictive file permissions on HRS and logging artifacts, including existing files.

## Housekeeping
- Eliminate `revision.rs` and establish `Cargo.toml` as the sole version authority.
- Correct misleading TOML configuration diagnostics.

## Terminal compatibility
- Investigate xterm compatibility improvements.
- Try in another terminal emulator (kde etc)