- Python now shows why a program was refused a login and hides stored
  secrets in error output. A four-character value ending in a newline
  stays hidden too. A program can use the full login reference even
  when the name itself starts with `login:` or a colon.
