use std::path::{Path, PathBuf};

use ai_file_search_indexer::IndexWriterGuard;
use ai_file_search_protocol::{Request, Response};

pub(super) fn refresh_paths(
    index_path: &Path,
    request: &Request,
    guard: Option<&mut IndexWriterGuard>,
    artifacts: &[PathBuf],
) -> Response {
    let Some(params) = request.params.as_object().filter(|p| p.len() == 1) else {
        return Response::error(request.id, "expected only paths");
    };
    let Some(paths) = params
        .get("paths")
        .and_then(serde_json::Value::as_array)
        .filter(|items| (1..=1024).contains(&items.len()))
    else {
        return Response::error(
            request.id,
            "paths must contain 1..=1024 relative file paths",
        );
    };
    let Some(paths) = paths
        .iter()
        .map(|p| p.as_str().map(String::from))
        .collect::<Option<Vec<_>>>()
    else {
        return Response::error(request.id, "paths must be strings");
    };
    let mut acquired;
    let writer = if let Some(guard) = guard {
        guard
    } else {
        acquired = match IndexWriterGuard::acquire(index_path) {
            Ok(guard) => guard,
            Err(error) => {
                return Response::error(
                    request.id,
                    format!("index writer acquire failed: {error}"),
                );
            }
        };
        &mut acquired
    };
    match writer.refresh_paths(&paths, artifacts) {
        Ok(summary) => {
            let count = summary.added + summary.updated + summary.removed + summary.unchanged;
            Response::success(request.id, super::summary_result(count, &summary))
        }
        Err(error) => Response::error(request.id, format!("incremental refresh failed: {error}")),
    }
}
