use super::*;

use crate::events::RecordingSink;

fn plan_parts(
    manifest: &ring_buffer::SessionManifest,
    start_100ns: i64,
    end_100ns: i64,
) -> Result<Vec<ExportPart>, ExportFailure> {
    plan::plan_parts(plan::select_range(manifest, start_100ns, end_100ns))
}

mod controller;
pub(crate) mod fixtures;
mod ledger;
mod planning;
