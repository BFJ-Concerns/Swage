- An agent you let read files but not run commands now has a shell of its
  own, `shell_read_only`. It can use the programs on your machine to look
  through the folders the agent may read, and can't change a file or reach
  the network. Where an agent's ordinary commands wait for your yes, it can
  look around with this one without asking. An agent you let list files and
  not read them has `shell_list_only`, which lists names in the agent's
  folders without reading the files inside them, while still reading the
  session's own saved tool results and, under Landlock, the machine's own
  programs and system files (such as `/usr` and `/etc`). On a system that
  can't hold a whole shell to those limits, Swage runs listing names (`ls`
  and `rg --files`), searching contents (`rg`, in `shell_read_only` alone)
  and continuing a saved result itself, without reading system files.
