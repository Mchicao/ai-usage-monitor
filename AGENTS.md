# Agent instructions

## Launching the widget

Never start the widget as a child of an agent session: no `Start-Process`, `&`, `nohup`, background shell or direct execution. It can be terminated when the session ends, even if it looked healthy right after launch (this happened on 2026-12-23).

Create it through WMI, so that it is not a child of the agent's shell. In PowerShell:

```powershell
Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
  CommandLine      = '"C:\Proyectos\ai-usage-monitor\ai-usage-monitor-rs\target\release\ai-usage-monitor-rs.exe"'
  CurrentDirectory = 'C:\Proyectos\ai-usage-monitor\ai-usage-monitor-rs'
}
```

- Adjust both paths if the checkout lives elsewhere. Append ` --popup` to `CommandLine` to open the panel immediately.
- `ReturnValue` must be `0`. Then check that the returned `ProcessId` is still running and that `http://127.0.0.1:8420/api/quota` responds.
- Only one instance can run. If the widget is already open, a second one exits by itself.
- The running widget is the user's daily instance: get authorization before stopping or replacing it. The release executable is locked while it runs, so stop it before `cargo build --release`, then relaunch it as above.
