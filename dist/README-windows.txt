sftpr for Windows (x86_64)
Version: 0.2.0

Run sftpr-windows-x86_64.exe. No installer or extra DLLs are required.

Config, saved sites, keys, logs and history live in:
  %APPDATA%\sftpr\

The executable is built with the Windows GUI subsystem, so no console window
opens. Diagnostics go to %APPDATA%\sftpr\logs\sftpr.log.

Note: this build was cross-compiled on Linux with cargo-xwin (MSVC toolchain).
It has not been run on a physical Windows machine in this environment.
