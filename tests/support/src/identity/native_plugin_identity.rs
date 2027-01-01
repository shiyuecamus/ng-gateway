mod abi;

use abi::{
    NgByteSlice, NgIdentityReceiver, NgLogSink, NgMetadataReceiver, NgPluginApiV5,
    NgPluginDescriptor, NgPluginIdentityV5, NgPluginMetadataV5, NG_ABI_MAJOR, NG_CAPABILITY_LOG,
    NG_CAPABILITY_METADATA, NG_PLUGIN_NORTHWARD, NG_PLUGIN_SOUTHWARD, NG_STATUS_INVALID_BUFFER,
    NG_STATUS_OK,
};
use std::{
    hint,
    mem::size_of,
    process, ptr,
    sync::atomic::{AtomicBool, Ordering},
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
    let identity = NgPluginIdentityV5 {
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
        process::abort();
    };
    let Some(visit) = receiver.receive else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let metadata = NgPluginMetadataV5 {
        version: NgByteSlice::from_static(b"1.0.0"),
        component_type: NgByteSlice::from_static(b"identity-fixture"),
        name: NgByteSlice::from_static(b"metadata fixture"),
        description: NgByteSlice::from_static(b"native initialization aborts"),
        schemas_json: NgByteSlice::from_static(schema.as_bytes()),
    };
    // SAFETY: The host borrows this reply only for the immediate callback.
    unsafe { visit(receiver.context, &metadata) }
}

unsafe extern "C" fn log_sink(_: NgLogSink) -> u32 {
    NG_STATUS_OK
}

unsafe extern "C" fn log_level(level: u8) -> u32 {
    if level <= 5 {
        NG_STATUS_OK
    } else {
        NG_STATUS_INVALID_BUFFER
    }
}

unsafe extern "C" fn poll_logs() -> u32 {
    static POLLED: AtomicBool = AtomicBool::new(false);
    if POLLED.swap(true, Ordering::AcqRel) {
        NG_STATUS_OK
    } else {
        abi::NG_STATUS_SHUTDOWN_INCOMPLETE
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ng_gateway_plugin_v5(major: u16, minimum_size: u32) -> *const NgPluginApiV5 {
    static API: NgPluginApiV5 = NgPluginApiV5 {
        descriptor: NgPluginDescriptor {
            capabilities: if cfg!(fixture_logging) {
                NG_CAPABILITY_METADATA | NG_CAPABILITY_LOG
            } else {
                NG_CAPABILITY_METADATA
            },
            ..NgPluginDescriptor::new(KIND, FINGERPRINT)
        },
        table_size: size_of::<NgPluginApiV5>() as u32,
        reserved: 0,
        identity: Some(identity),
        metadata: Some(metadata),
        set_log_sink: if cfg!(fixture_logging) {
            Some(log_sink)
        } else {
            None
        },
        set_max_log_level: if cfg!(fixture_logging) {
            Some(log_level)
        } else {
            None
        },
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
        southward_session_capabilities: None,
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
        commissioning_features: None,
        start_commissioning: None,
        extend_southward_reads: None,
        validate_driver_models: None,
        poll_log_retirement: if cfg!(fixture_logging) {
            Some(poll_logs)
        } else {
            None
        },
    };
    hint::black_box(env!("NG_FIXTURE_ID"));
    if major != NG_ABI_MAJOR || minimum_size > API.table_size {
        return ptr::null();
    }
    &API
}
