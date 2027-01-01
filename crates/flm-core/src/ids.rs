use uuid::Uuid;

pub type InstanceId = Uuid;
pub type OperationId = Uuid;
pub type RuntimeId = Uuid;

pub fn new_instance_id() -> InstanceId {
    Uuid::new_v4()
}

pub fn new_operation_id() -> OperationId {
    Uuid::new_v4()
}
