# Jobs

This page covers `job_start`, `job_read`, `job_stop` and `job_list`.

A job is a long command that runs in the guest detached from the guest agent. `job_start` returns its job ID at once.
The command's output, standard output and standard error together, goes to one log in the guest. Read it with
`job_read`, find jobs again with `job_list`, and stop one with `job_stop`. A job survives a restart of the guest agent
and a restart of the server. A reset or a deletion of the VM removes its jobs.

`wait_for` can wait for a job with the `job_done` and `job_output` conditions, as [Console and
waits](console-and-waits.md#conditions) describes. All the job tools need the guest agent, and `job_read` and
`job_list` work in read-only mode.

## Job states

`job_read` returns a job's output from a byte offset, with its state. Pass the `next` value it returns back as `since`
to read on. A job is in one of these states:

- `starting` or `running`.
- `exited`, with its exit code.
- `ended without status`, when the job's process is gone without an exit code, as after a reboot or a forced stop.

`job_list` gives each job's state and start time in seconds since the epoch.

## Linux guests

A Linux job keeps its files in `/var/lib/virtmanager-mcp/jobs/<id>/` in the guest. It runs `/bin/sh` as root, under
`systemd-run`, or under `setsid` when the guest has no systemd. The launcher refuses a job directory parent that is a
symbolic link, or is not a root-owned directory with mode 700.

Where the guest's environment lacks `--default-signal`, as with busybox and coreutils before 9, the job starts with
`SIGINT` and `SIGQUIT` ignored. Under systemd, `SIGPIPE` keeps its default action, so pipelines such as `cmd | head`
end quietly.

`job_stop` sends `SIGTERM` to the job's process group, which still records the exit code. With `force` it sends
`SIGKILL`. It refuses a job whose process is no longer the one it started.

## Windows guests

A Windows job keeps its files in `C:\ProgramData\virtmanager-mcp\jobs\<id>\`. It runs as a PowerShell script as
`SYSTEM` in session 0, without a desktop, so it cannot open windows that the screen shows. The server starts it through
WMI, and its output is UTF-8.

`job_start` refuses to run when that directory or its parent is a junction or a symbolic link, is owned by anyone but
`SYSTEM` or `Administrators`, or grants access to anyone else.

A job's exit code follows `powershell -File`: the code passed to `exit`, 1 after an uncaught error, and 0 otherwise,
even after a failing native program. End a job with `exit $LASTEXITCODE` to pass on a program's code.

`job_stop` ends the job's process tree at once with `taskkill /T /F`, with or without `force`, and the job then reads
`ended without status`. Processes outside that tree keep running, such as those the job started through WMI, or whose
parent has already exited.

While a reader such as the agent holds the log file open, the job's output waits in memory, up to 64 MiB. The job drops
output beyond that, and a line in the log says how many bytes.

Reading a job's state depends on the guest agent's English error texts for a missing or locked file. On a guest in
another display language, `job_read`, `job_list` and the job conditions may fail.
