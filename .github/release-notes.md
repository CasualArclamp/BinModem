Download `binmodem.exe` and run it; `dialsnoop.exe` beside it is the call reader on its own. There is nothing to install, and no Visual C++ redistributable is needed because the C runtime is linked in.

```
binmodem.exe                  a modem on a real line
binmodem.exe --devices        what audio this machine has
binmodem.exe --telnet         a board over a socket
binmodem.exe --capture        replay the golden capture
binmodem.exe --review         read a recording of a call
dialsnoop.exe                 the same reader, as a program of its own
```

[docs/usage.md](https://github.com/CasualArclamp/BinModem/blob/main/docs/usage.md) has the setup.

## What's new in 6.4.1

Version 6.4.1 corrects **Log in, then PPP** for a far end that shows a menu and no login prompt.

### Login script

- The script now starts PPP when the far end is quiet for 8 seconds and has not asked for a name. The far end can show text before the quiet.
- Before this change, a first screen with no `login:` prompt stopped the script. After 45 seconds the transcript said *no login prompt came* (#168).
- A `login:` prompt still gets its answer first.
- The transcript says *the far end asked for no login and went quiet, so this end starts PPP*.
- This change has unit tests only. It is not tested on a live call.
