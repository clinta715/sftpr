sftpr for Windows (x86_64)
Version: 0.3.1

Extract the sftpr-windows-x86_64 GitHub Actions artifact and run sftpr.exe.
A locally packaged copy may be named sftpr-windows-x86_64.exe.

Config, saved sites, keys, logs and history live in:
  %APPDATA%\sftpr\

The executable is built with the Windows GUI subsystem, so no console window
opens. Diagnostics go to %APPDATA%\sftpr\logs\sftpr.log.

GitHub Actions builds the artifact on Windows. Local packages can also be
cross-compiled on Linux with cargo-xwin (MSVC toolchain).
