# Building narwhal-types on Windows

Native Windows GNU and MSVC builds use an external Protocol Buffers compiler.
Install `protoc.exe` and put it on `PATH`, or set `PROTOC` to its full path
for the current shell. An explicit `PROTOC` takes precedence over `PATH`.
Leave `PROTOC_INCLUDE` unset unless you need an additional include directory.

From the repository root in PowerShell, check the compiler against the actual
schema before building the Rust dependencies.

```powershell
$env:PROTOC = 'C:\Program Files\protobuf\bin\protoc.exe'  # Adjust or use PATH.
.\narwhal\scripts\check-protoc.ps1
cargo test --locked -p narwhal-types --test transaction_proto
```

The script only generates a temporary descriptor. The Rust test exercises
the generated transaction type and checks its wire format. If the build fails
in RocksDB's bindgen step, check the separate native C++ toolchain and
`libclang` installation. `LIBCLANG_PATH` can point to the directory containing
`libclang.dll`.

Cargo tracks changes to `PROTOC` and `PROTOC_INCLUDE` on Windows. If you switch
compilers using only `PATH`, set `PROTOC` explicitly to trigger regeneration.
Non-Windows builds continue to use the bundled compiler.
