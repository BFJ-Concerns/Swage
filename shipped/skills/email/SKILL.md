---
name: Email
description: Find, read, search, answer, forward, send and tidy email in the person's own mail account. Use when they ask what is in their inbox or what someone wrote to them, want a message written, answered, forwarded, filed or deleted, want an attachment saved or sent, or want their email account set up.
---

# Email

Himalaya is a command-line mail program that signs in to the person's own mail
account. Run it with `shell`. When the person asks you to send, answer or
forward something, that request is the go-ahead: write it, send it in the same
turn, and tell them who it went to and what it said.

## Is it set up?

Before the first mail command of a conversation, run
`himalaya --version; himalaya account list`. If the shell can't find
`himalaya`, try `~/.local/bin/himalaya`, and use that path in every command
below.

- An account that is listed is ready. Use it as it is.
- Read `references/setup.md` if Himalaya is missing or older than version 3,
  or if the account the person means is not listed. The commands here are for
  version 3.
- An Outlook.com, Hotmail or Live address that is not listed can't be set up
  this way, because Microsoft takes no password from a mail program. Go to
  *Mail in the browser*.

Commands use the account marked `default`. `-a NAME` chooses another.

If a command fails because Swage has no such login or is holding it back, the
result's `refused` names the login. Put that right as the `shell` and `login`
tools describe, then run the command again. If it is the provider that refuses
the password, see the end of `references/setup.md`.

## Find and read

```sh
himalaya envelope list                  # the inbox, newest first
himalaya envelope list -m sent -r       # sent mail, showing who each went to
himalaya envelope list -s 50 -p 2       # 50 to a page, second page
himalaya mailbox list                   # the folders
himalaya envelope search --sort newest-first 'from:bob subject:lunch'
himalaya message read ID
```

An ID belongs to one folder. For a message outside the inbox, give the same
`-m FOLDER` to every command that takes its ID. `inbox`, `sent`, `drafts` and
`trash` work as folder names whatever the provider calls them.

A search covers one folder, the inbox unless you give `-m`. Put the whole query
in single quotes. Terms side by side must all match:

- `from:` `to:` `cc:` `bcc:`, or `with:` for any of the four: a name, an
  address or `@domain`
- `subject:` `body:`, or a word on its own for the whole message
- `"an exact phrase"`, also after a field: `subject:"project plan"`
- `is:unread` `is:read` `is:flagged` `is:answered`
- `date:2026-11-14` `date:2026-11` `date:today`, `date:3d` for the last three
  days, `date:2w` for the last two weeks, or a range, with either end left open
  if need be: `date:2026-11-01..2026-11-14`, `date:2026-11..`
- `or`, `not` and brackets: `from:bob (subject:lunch or subject:dinner)`

When a search finds nothing, try fewer words or another folder before you say
the message isn't there. To see which messages carry an attachment, add
`--has-attachment` to a list or search; the search term `has:attachment` is
refused on IMAP accounts, which most are.

Reading leaves a message marked unread. Add `--seen` to mark it read.

To save attachments for the person, give a folder of theirs with `-d`, and name
the same folder in the call's `needs`, as `folder:~/Downloads`. Without `-d`
they land where the person won't find them.

```sh
himalaya attachment download ID -d ~/Downloads
```

## Send

`--send` is what sends. Without it these commands print the message, report
success and send nothing. Give the text through a quoted heredoc, so that
quotes, `$` and leading hyphens arrive as written.

A new message:

```sh
himalaya --json message compose --to ADDRESS -s "SUBJECT" --send <<'END_OF_EMAIL'
TEXT
END_OF_EMAIL
```

An answer, which fills in the recipient and subject, quotes the original below
your text and keeps the thread together. `--all` answers everyone on it:

```sh
himalaya --json message reply ID --send <<'END_OF_EMAIL'
TEXT
END_OF_EMAIL
```

A forward, which takes the original's text and attachments with it:

```sh
himalaya --json message forward ID --to ADDRESS --send <<'END_OF_EMAIL'
TEXT
END_OF_EMAIL
```

All three take `--cc`, `--bcc` and `--attach PATH`. Repeat a flag for more than
one address or file.

The message goes out from the person, so write it as them. To answer something
they mention ("tell Bob 12:30 is fine"), find that message and reply to it. For
an address you don't have, search for the name with `with:`, in `-m sent` too,
and read it from a message's headers.

The command answers with a receipt:

- `"sent": true` means the message has gone, even if the exit code is 3 or
  `errors` lists something. That is only the copy for the Sent folder failing.
  Don't send again, because it would arrive twice.
- An error with code `recipient-refused` means that it went to nobody,
  including any good addresses. Correct the address and send again.
- If the command was cut off before a receipt, the message may have gone. Look
  in `-m sent` before sending again.

If the person asks for a draft, use `--save drafts` in place of `--send`.

## File and tidy

```sh
himalaya message move --to FOLDER ID    # out of the inbox, or add --from FOLDER
himalaya message delete ID              # to the trash
himalaya flag add --flag seen ID        # or: flagged, answered
himalaya flag remove --flag seen ID     # back to unread
```

`message move` takes `--from` where other commands take `-m`. Deleting a
message that is already in the trash removes it for good.

Each takes several IDs at once. For anything else, `himalaya COMMAND --help`
lists what a command accepts.

## Mail in the browser

Where the provider or the person's organisation takes no password from a mail
program, use its webmail. Open it with `browser_navigate`. If it isn't signed
in, bring up the sign-in page and call `browser_hand_over` for the person to
sign in. The site stays signed in for later conversations. Then read, search,
write and send there with `browser_act`. A request to send is the go-ahead
there too.
