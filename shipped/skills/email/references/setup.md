# Setting up a mail account

At the end, `account check` passes for the person's address in your own setup,
and you carry on with what they first asked for. You need their email address,
and the name they want on their mail if you don't know it. For an Outlook.com,
Hotmail or Live address, stop here and use the browser, as *Mail in the browser*
in `SKILL.md` describes.

Everything you install or write goes in `~/.local/share/swage-email`, where
later conversations look for it. Writing there needs `folder:~/` in `needs`;
using it afterwards doesn't.

## Install Himalaya

Skip this if `~/.local/share/swage-email/himalaya --version` prints a version.
Otherwise run the block, which also puts right an install left unfinished.

```sh
set -e
mkdir -p ~/.local/share/swage-email
cd ~/.local/share/swage-email
installer=$(curl -fsSL https://raw.githubusercontent.com/pimalaya/himalaya/master/install.sh)
PREFIX=$PWD sh -c "$installer"
bin/himalaya --version
cat > himalaya <<'END'
#!/bin/sh
exec ~/.local/share/swage-email/bin/himalaya -c ~/.local/share/swage-email/config.toml "$@"
END
chmod +x himalaya
```

The `himalaya` this writes runs the installed program with your settings alone,
so always call it and not the one in `bin`.

## Have the password stored

If the person's own Himalaya settings, usually `~/.config/himalaya/config.toml`,
already have this address, copy its servers, user names and password command
into the account you write below. With a password command from there, no login
is needed.

Otherwise look in `login`'s `list` for one that fits. If there is none, `ask`
for it with the email address as `username` and no `site`, because a login kept
for a website is given to no program.

Many providers refuse the person's usual password here and want an app
password, one made for a single program. Tell the person which they need and
where to make it, both in `purpose` and in your reply:

- Gmail: https://myaccount.google.com/apppasswords. Google offers it only once
  2-Step Verification is on.
- iCloud: https://support.apple.com/en-us/102654
- Fastmail: https://www.fastmail.com/help/articles/360058752854/
- Any other provider: see what its help pages say about IMAP or mail programs.

You can write the settings while you wait.

## Write the settings

They go in `~/.local/share/swage-email/config.toml`. If it already holds other
accounts, add this one beside them. Give the account both its `imap` and its
`smtp` lines, so that it can read and send.

```toml
[accounts.NAME]
default = true
email = "ADDRESS"
display-name = "THE PERSON'S NAME"

imap.server = "imaps://IMAP_HOST:993"
imap.sasl.plain.username = "ADDRESS"
imap.sasl.plain.password.command = ["swage-login", "login:LOGIN NAME"]

smtp.server = "smtps://SMTP_HOST:465"
smtp.sasl.plain.username = "ADDRESS"
smtp.sasl.plain.password.command = ["swage-login", "login:LOGIN NAME"]

message.send.save-copy = true
```

- `NAME` is a short name of your choosing for the account, without spaces.
- `default = true` goes on one account in the file only.
- `login:LOGIN NAME` is the login's `name` exactly as `login` lists it.
- `message.send.save-copy = true` keeps a copy of what is sent in the Sent
  folder. Leave it out for Gmail, which files its own.
- For a server on port 587, use `smtp.server = "smtp://SMTP_HOST:587"` and add
  `smtp.starttls = true`.
- One key that Himalaya doesn't know makes it refuse the whole file. Keys such
  as `backend.type` or `folder.aliases`, in the person's settings or in examples
  found elsewhere, are for older versions. The ones it knows are in
  `share/doc/himalaya/config.sample.toml`, in the same folder.

What differs by provider:

Gmail

```toml
imap.server = "imaps://imap.gmail.com:993"
smtp.server = "smtps://smtp.gmail.com:465"
mailbox.alias.sent = "[Gmail]/Sent Mail"
mailbox.alias.drafts = "[Gmail]/Drafts"
mailbox.alias.trash = "[Gmail]/Trash"
mailbox.alias.archive = "[Gmail]/All Mail"
```

iCloud, whose IMAP user name is only the part of the address before the `@`,
while SMTP takes the whole address

```toml
imap.server = "imaps://imap.mail.me.com:993"
smtp.server = "smtp://smtp.mail.me.com:587"
smtp.starttls = true
mailbox.alias.sent = "Sent Messages"
```

Fastmail

```toml
imap.server = "imaps://imap.fastmail.com:993"
smtp.server = "smtps://smtp.fastmail.com:465"
```

For any other provider, take the servers from its help pages.

## Check it

Once the password can be fetched:

```sh
~/.local/share/swage-email/himalaya account check -a NAME
~/.local/share/swage-email/himalaya mailbox list -a NAME
```

`account check` tries both reading and sending, and exits 3 if either fails,
saying which. If `mailbox list` shows the sent, drafts or trash folder under an
unusual name, add a `mailbox.alias` line for it as in the Gmail settings.

## If the provider refuses the password

What to do depends on where the password comes from:

- **The person's own settings**, or a password command copied from them. The
  refusal may pass, or their sign-in may have expired. Leave it as it is, do the
  task in the browser, and tell them that their provider refused the sign-in.
- **A login kept in Swage**, in your settings. It most likely holds their usual
  password where an app password is needed, or an app password that has since
  been withdrawn. `ask` for the right one under a new name, and put that name in
  both `password.command` lines.

If the provider or their organisation allows no password at all, use the
browser, as *Mail in the browser* in `SKILL.md` describes. Take the account out
of your settings only if you added it in this conversation.
