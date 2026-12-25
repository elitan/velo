use northstack::RpcError;
use velo_core::VeloError;

/// Convert a core/engine error cleanly into a `northstack::RpcError`.
pub fn map_velo_err(err: VeloError) -> RpcError {
    match err {
        VeloError::InvalidInput(msg) => RpcError::bad_request(msg),
        VeloError::NotFound(msg) => RpcError::not_found(msg),
        VeloError::AlreadyExists(msg) | VeloError::Conflict(msg) => RpcError::conflict(msg),
        VeloError::Postgres(msg) => RpcError::bad_request(msg),
        other => RpcError::internal(other),
    }
}
