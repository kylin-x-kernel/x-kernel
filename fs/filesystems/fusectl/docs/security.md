# fusectl security

## Trust boundary

fusectl exposes only an empty directory tree; it accepts no user input and
stores no state. There is no write path, so no untrusted data crosses into
kernel state.

## Unsafe

None. The crate uses only safe kvfs builders (`SimpleFs`, `DirMapping`,
`SimpleDir`).

## Failure handling

Registration uses a single `expect` justified by CG-021 (each statically
named filesystem registers once via its unique linker init entry). Mount
failure surfaces as a normal `VfsError` to the caller.