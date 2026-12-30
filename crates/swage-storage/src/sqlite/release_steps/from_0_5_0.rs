//! 0.5.0 and earlier releases identified scheduled delivery records solely by
//! `run_id IS NOT NULL`, which schedule deletion or run retention clears. The
//! next form stores a durable `scheduled` flag derived from the run link at
//! upgrade.

use super::{ColumnValue, Step};

pub(super) const STEP: Step = Step {
    values: &[ColumnValue {
        table: "delivery_records",
        column: "scheduled",
        value: "run_id IS NOT NULL",
    }],
    ..Step::BY_NAME
};
