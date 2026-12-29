- An agent you let read files but not run commands now has a shell of its
  own, `shell_read_only`. It can use the programs on your machine to look
  through the folders the agent may read, and can't change a file or reach
  the network. Where an agent's ordinary commands wait for your yes, it can
  look around with this one without asking. An agent you let list files and
  not read them has `shell_list_only`, which shows it their names alone. On
  a system that can't hold a command to that, both still search with `rg`
  and list with `ls`.
