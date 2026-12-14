use std::ops::Deref;
use std::sync::Arc;

use voxlink_core::service::ServiceState;

#[derive(Clone)]
pub struct BusinessState(pub Arc<ServiceState>);

impl Deref for BusinessState {
    type Target = ServiceState;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub fn shared_state() -> BusinessState {
    BusinessState(Arc::new(ServiceState::new()))
}
