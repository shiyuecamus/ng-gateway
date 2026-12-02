mod abi;

use abi::{
    NgByteSlice, NgIdentityReceiver, NgMetadataReceiver, NgPluginApiV1, NgPluginDescriptor,
    NgPluginIdentityV1, NgPluginMetadataV1, NG_ABI_MAJOR, NG_PLUGIN_NORTHWARD, NG_PLUGIN_SOUTHWARD,
    NG_STATUS_INVALID_BUFFER,
};

const FINGERPRINT: [u8; 32] = *include_bytes!("fingerprint.bin");
const KIND: u32 = if cfg!(fixture_northward) {
    NG_PLUGIN_NORTHWARD
} else {
    NG_PLUGIN_SOUTHWARD
};

unsafe extern "C" fn identity(receiver: NgIdentityReceiver) -> u32 {
    let Some(visit) = receiver.receive else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let identity = NgPluginIdentityV1 {
        boot_contract: NgByteSlice::from_static(env!("NG_FIXTURE_CONTRACT").as_bytes()),
        sdk_version: NgByteSlice::from_static(env!("NG_FIXTURE_SDK").as_bytes()),
        build_id: option_env!("NG_FIXTURE_BUILD_ID")
            .map(|value| NgByteSlice::from_static(value.as_bytes()))
            .unwrap_or_else(NgByteSlice::absent),
    };
    // SAFETY: The host borrows this reply only for the immediate callback.
    unsafe { visit(receiver.context, &identity) }
}

unsafe extern "C" fn metadata(receiver: NgMetadataReceiver) -> u32 {
    let Some(schema) = option_env!("NG_FIXTURE_SCHEMAS") else {
        std::process::abort();
    };
    let Some(visit) = receiver.receive else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let metadata = NgPluginMetadataV1 {
        version: NgByteSlice::from_static(b"1.0.0"),
        component_type: NgByteSlice::from_static(b"identity-fixture"),
        name: NgByteSlice::from_static(b"metadata fixture"),
        description: NgByteSlice::from_static(b"native initialization aborts"),
        schemas_json: NgByteSlice::from_static(schema.as_bytes()),
    };
    // SAFETY: The host borrows this reply only for the immediate callback.
    unsafe { visit(receiver.context, &metadata) }
}

#[unsafe(no_mangle)]
pub extern "C" fn ng_gateway_plugin_v1(major: u16, minimum_size: u32) -> *const NgPluginApiV1 {
    static API: NgPluginApiV1 = NgPluginApiV1 {
        descriptor: NgPluginDescriptor::new(KIND, FINGERPRINT),
        table_size: core::mem::size_of::<NgPluginApiV1>() as u32,
        reserved: 0,
        identity: Some(identity),
        metadata: Some(metadata),
        set_log_sink: None,
        set_max_log_level: None,
        create_factory: None,
        release_factory: None,
        start_factory_operation: None,
        cancel_operation: None,
        release_operation: None,
        release_object: None,
        create_northward_instance: None,
        start_northward_operation: None,
        visit_factory_capabilities: None,
        create_southward_instance: None,
        start_southward_operation: None,
        southward_schedule: None,
        prepare_southward_collection: None,
        start_southward_collection: None,
        visit_collection: None,
        resolve_southward_control: None,
        start_southward_control: None,
        invoke_capability: None,
        borrow_capability_reply: None,
        southward_preparation_bytes: None,
        start_southward_material: None,
        retained_material_bytes: None,
        project_driver_properties: None,
        convert_driver_model: None,
    };
    std::hint::black_box(env!("NG_FIXTURE_ID"));
    if major != NG_ABI_MAJOR || minimum_size > API.table_size {
        return core::ptr::null();
    }
    &API
}
