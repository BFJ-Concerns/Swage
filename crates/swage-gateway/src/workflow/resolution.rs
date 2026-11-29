//! Which workflow a name or an id means.
//!
//! A topic's effective workflows are the scripts saved in it and the ones
//! its skills carry, shipped or authored. A saved script shadows a carried
//! one of the same name, and the first carrier of a name shadows the rest. A
//! carried workflow's id is derived from where its skill comes from, so
//! resolving by id never lands on another carrier's source or grants.
