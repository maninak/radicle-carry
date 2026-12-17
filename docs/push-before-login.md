# Push before you log in

Lingering keeps your user services running without a login. Turn it on with `loginctl enable-linger`.

To push before you log in, for example after a reboot with lingering on, give the service your passphrase as an encrypted credential. It needs systemd 256 or newer, and anything that runs as you can still decrypt it, so it is your call:

```sh
mkdir -p ~/.config/rad-carry &&
systemd-ask-password -n 'Radicle passphrase:' | systemd-creds encrypt --user --name=rad-passphrase - ~/.config/rad-carry/passphrase.cred
systemctl --user edit rad-carry
```

In the editor, add the following, with `/path/to/rad-carry` replaced by the path on the `ExecStart` line of `systemctl --user cat rad-carry`:

```ini
[Service]
LoadCredentialEncrypted=rad-passphrase:%h/.config/rad-carry/passphrase.cred
ExecStart=
ExecStart=/bin/sh -c 'RAD_PASSPHRASE="$$(cat "$$CREDENTIALS_DIRECTORY/rad-passphrase")" exec /path/to/rad-carry run'
```

Then restart the service so it takes the credential: `systemctl --user restart rad-carry`.

To undo it, run `systemctl --user revert rad-carry`, then `rad carry service install` again, and delete `~/.config/rad-carry/passphrase.cred`.
