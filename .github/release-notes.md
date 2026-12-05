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

## What's new in 6.3.1

Version 6.3.1 keeps many PPP accounts, and repairs a V.90 call to some servers.

### PPP logins

- The Network window has a **login** box. Each login has a name, a user name, a password and a **then type** command.
- **New**, **Rename** and **Delete** change the list. Changes to the fields go into the selected login.
- A contact in the dialler can name a login. When you call that contact, BinModem selects its login.
- In a script, `@login Netstalgia` selects that login, then logs in.
- The logins are in `logins.txt`, beside `contacts.txt`. The passwords are in plain text, the same as the password in the settings file. Thus make new passwords for these accounts.

### V.90: Ri upside down

- Digital modems do not agree on the sign of TRN1d. V.90 gives two rules for it.
- Some V.92 servers use the other rule. BinModem then read Ri as R-bar, did not send CP, and the call stopped with "no B1d from the digital modem".
- BinModem now accepts a steady R-bar before R as R upside down. It turns over each symbol after that. The transcript shows a note.
- This change is not tested on a live call.
