- `just data-root-algorithms <data root>` names the algorithm of each hash
  and key Swage keeps in a data root to protect something, and fails on a
  hash other than SHA-384 or SHA-512. A key or certificate of your own under
  the data root's `secrets` directory is named and never fails the check,
  and anything it could not read is listed as unread.
