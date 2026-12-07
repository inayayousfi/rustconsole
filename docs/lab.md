# Development lab

The lab measures a real stream from a Windows development host on a Linux machine, without a display. `scripts/lab.sh` drives both machines, so a run is one command.

## What a run does

`scripts/lab.sh up` copies the working tree, including uncommitted files, to the Windows host over SSH, builds the host with the `development` feature and the test game, installs both under the workspace's `run` folder, then starts the development host and the test game.

`scripts/lab.sh stream NAME` builds `rustconsole-lab` here, receives and decodes the stream for the given time, writes one JSON line per 500 ms to `.lab/runs/`, and prints a summary. `--scenario FILE` sends the stream through the lab relay, which imitates a bad network; scenario files live in `scripts/lab-scenarios/`. `--max-mbps` plays the user's bitrate cap.

`scripts/lab.sh suite` runs a direct stream and every scenario in turn. `scripts/lab.sh stop` stops the development host and the test game.

The link between the machines changes from one minute to the next, so one run of each version proves little. To compare versions, `scripts/lab.sh save NAME` keeps a copy of the built host and `scripts/lab.sh use NAME` runs that copy, so runs of two versions can alternate without a rebuild. `LAB_BINARY` runs another build of `rustconsole-lab` on the player side.

The development host also writes `C:\ProgramData\RustConsole\development-events.txt`, a timestamped list of keyframes, abandoned frames and bitrate changes for the latest session, and `development-stages.txt`, the median time of each capture and encode stage.

## Setup

`.lab/config` is a shell file that is not committed. It sets `LAB_SSH`, the SSH destination of the Windows host, `LAB_HOST`, the host's address as seen from here, and `LAB_WINDOWS_WORKSPACE`, the Windows folder that receives the copy.

The Windows host needs what an ordinary host build needs. It also needs two objects that the repository does not create:

- the service `RustConsoleHostDev`, running `<workspace>\run\rustconsole-host.exe` as LocalSystem with manual start;
- the scheduled task `RustConsoleLabGame`, running `<workspace>\run\rustconsole-test-game.exe --duration-seconds 3600` in the interactive session.

The development host listens on UDP 47998, so it runs beside the installed host on 47999. It discards remote input. The player side reads the host password from the secret store, so a normal player must have connected to that host once.

While the lab runs, the test game holds the Windows desktop.
