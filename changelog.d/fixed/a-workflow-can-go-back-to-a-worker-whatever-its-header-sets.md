- A workflow script whose `defaults` set `elements`, `variables`, `assembly`, a
  model, a role or anything else a worker is opened with can send that worker
  its next message, and can continue an earlier call. A worker opened with
  `null` for one of them stays without it. The handle of a worker whose call
  failed now reads as `done`.
