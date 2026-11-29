//! The gateway process itself: its health (`/api/health`), the workflow
//! capabilities it gates (`/api/capabilities`), its restart
//! (`/api/settings/restart`) and its shutdown (`/api/shutdown`), with the
//! check that a shutdown request came from this machine.
