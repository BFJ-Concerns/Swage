# Setting up a mail account

At the end, `himalaya account check` passes for the person's address and you
carry on with what they first asked for. You need their email address, and the
name they want on their mail if you don't know it. For an Outlook.com, Hotmail
or Live address, stop here and use the browser, as *Mail in the browser* in
`SKILL.md` describes.

## Install Himalaya

Skip this if `himalaya --version` already shows version 3. Some systems'
packages are still version 2, which these instructions don't fit.

This puts the latest release in `~/.local/bin`. Name `folder:~/` in the `needs`
of the `shell` call:

```sh
curl -sSL https://raw.githubusercontent.com/pimalaya/himalaya/master/install.sh | PREFIX=~/.local sh
~/.local/bin/himalaya --version
```

`~/.local/bin` may not be on the shell's PATH, so go on calling it as
`~/.local/bin/himalaya`. Where the person uses Homebrew, `brew install himalaya`
does instead.

## Have the password stored

Look in `login`'s `list` for one that fits. If there is none, `ask` for it with
the email address as `username` and no `site`, because a login kept for a
website is given to no program.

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

They are in `~/.config/himalaya/config.toml`. Writing there needs `folder:~/` in
`needs`; using Himalaya afterwards doesn't. If the file exists, add the new
account to it and leave the rest as it is.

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
- `default = true` goes on one account only.
- `login:LOGIN NAME` is the login's `name` exactly as `login` lists it.
- `message.send.save-copy = true` keeps a copy of what is sent in the Sent
  folder. Leave it out for Gmail, which files its own.
- For a server on port 587, use `smtp.server = "smtp://SMTP_HOST:587"` and add
  `smtp.starttls = true`.
- One key that Himalaya doesn't know makes it refuse the whole file. Examples
  found elsewhere, with keys such as `backend.type` or `folder.aliases`, are for
  older versions.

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

Once the login is stored:

```sh
himalaya account check -a NAME
himalaya mailbox list -a NAME
```

`account check` tries both reading and sending, and exits 3 if either fails,
saying which. If `mailbox list` shows the sent, drafts or trash folder under an
unusual name, add a `mailbox.alias` line for it as in the Gmail settings.

If the provider refuses the password, the person has most likely stored their
usual one where an app password is needed. `ask` for the right one under a new
name, and put that name in both `password.command` lines. If the provider or
their organisation allows no password at all, take the account out of the
settings again and use the browser, as *Mail in the browser* in `SKILL.md`
describes.
