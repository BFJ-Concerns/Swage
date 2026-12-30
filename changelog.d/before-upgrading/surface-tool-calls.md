- Check plugins, hooks and skills that choose surface calls by name or
  inspect their arguments. Agents now use `surface_read`, `surface_write`
  and `surface_library` for all surface work. The last two use `action`.
  A hook that watches only `surface` will miss new calls. Existing calls
  still run with their original arguments, and `surface` remains the
  permission for other conversations and for editing saved entries.
