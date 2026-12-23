- With `sandbox.network` at `open`, as it is unless you changed it, agents'
  sandboxed commands are refused the port number the gateway listens on
  (3000 by default), on every machine. A development server that a command
  tests on that port needs another port, or give the gateway a different one.
