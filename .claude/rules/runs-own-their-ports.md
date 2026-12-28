---
paths:
  - "**/scripts/**"
  - "**/scratch/**"
  - "**/tests/**"
  - "**/*compose*.y*ml"
---

# A run owns its ports

A replay, gate, soak or check that starts a server, a database or a compose
stack must not run over something else that answers on the same port.

- Probe each port before starting, and refuse one that anything already holds.
- Exit non-zero when the server or database fails to start
  (`address already in use`, `could not start server`, `already exists`), and
  pass that failure up through every wrapper. A chain stops at a failed run; it
  never runs its queries over whatever answered.
- Check that what answers is the process the script started (its PID, its
  container ID, or a marker it wrote), before anything reads from it.
- Stop everything the script started when it exits
  (`trap cleanup EXIT INT TERM HUP`): each process by the PID the script
  recorded for it, never a whole group and never by port, since a port listing
  may name processes the run did not start; or the compose project. Then check
  that the ports are free, and warn, naming what still holds one.
- Two runs that use the same default ports never run side by side: give one
  its own ports through the script's port variables.
- A query script turns off the developer's client config (`psql -X`), so a
  shell's rc file cannot change its output.

The first look at a run reads its own server log, past the startup lines, for
those errors, and checks that its own data advances: "running" is said only on
that evidence. A new script that starts a server or a database gets these
guards before its first run, and a result from a run that skipped them is
repeated, never reported.

**Why:** a server and a database left on the default ports answer for a run
that failed to start, and nothing downstream notices until the results are
read.
