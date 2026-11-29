//! Points where a test holds workflow code to stage an interleaving.
//!
//! Each pause is keyed by its point and its subject, so two tests staging
//! the same point on different runs do not release each other. Production
//! builds carry none of this.
