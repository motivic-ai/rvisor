use super::*;

#[test]
fn win_luid_and_handle_basics() {
    let luid = WinLuid::new(0x1234_5678, 0x9abc_def0);
    let raw = luid.to_bytes();
    assert_eq!(WinLuid::from_bytes(&raw).unwrap(), luid);
    assert_eq!(luid.to_string(), "LUID(0x9abcdef0:0x12345678)");
    assert_eq!(
        WinLuid::from_bytes(&raw[..WinLuid::WIRE_LEN - 1]),
        Err(DxgError::BufferTooShort {
            expected: WinLuid::WIRE_LEN,
            actual: WinLuid::WIRE_LEN - 1,
        })
    );

    assert!(D3dkmtHandle::NULL.is_null());
    assert!(!D3dkmtHandle::new(0x4000_0001).is_null());
}

#[test]
fn dxg_wire_structs_roundtrip() {
    let adapter_info = D3dkmtAdapterInfo {
        adapter_handle: D3dkmtHandle::new(0x11),
        adapter_luid: WinLuid::new(0x22, 0x33),
        num_sources: 2,
        present_move_regions_preferred: 1,
    };
    assert_eq!(
        D3dkmtAdapterInfo::from_bytes(&adapter_info.to_bytes()).unwrap(),
        adapter_info
    );

    let open = D3dkmtOpenAdapterFromLuid {
        adapter_luid: WinLuid::new(0xaa, 0xbb),
        adapter_handle: D3dkmtHandle::new(0xcc),
    };
    assert_eq!(
        D3dkmtOpenAdapterFromLuid::from_bytes(&open.to_bytes()).unwrap(),
        open
    );

    let close = D3dkmtCloseAdapter {
        adapter_handle: D3dkmtHandle::new(0x42),
    };
    assert_eq!(
        D3dkmtCloseAdapter::from_bytes(&close.to_bytes()).unwrap(),
        close
    );

    let create_dev = D3dkmtCreateDevice {
        adapter: D3dkmtHandle::new(1),
        reserved3: 2,
        flags: 3,
        device: D3dkmtHandle::new(4),
        command_buffer: 0x1000_2000_3000_4000,
        command_buffer_size: 5,
        reserved: 6,
        allocation_list: 0x5000_6000_7000_8000,
        allocation_list_size: 7,
        reserved1: 8,
        patch_location_list: 0x9000_a000_b000_c000,
        patch_location_list_size: 9,
        reserved2: 10,
    };
    assert_eq!(
        D3dkmtCreateDevice::from_bytes(&create_dev.to_bytes()).unwrap(),
        create_dev
    );

    let destroy_dev = D3dkmtDestroyDevice {
        device: D3dkmtHandle::new(0x99),
    };
    assert_eq!(
        D3dkmtDestroyDevice::from_bytes(&destroy_dev.to_bytes()).unwrap(),
        destroy_dev
    );

    let adapter_type = D3dkmtAdapterType {
        value: (1 << 0) | (1 << 7) | (1 << 11),
    };
    assert_eq!(
        D3dkmtAdapterType::from_bytes(&adapter_type.to_bytes()).unwrap(),
        adapter_type
    );
    assert!(adapter_type.render_supported());
    assert!(!adapter_type.display_supported());
    assert!(adapter_type.paravirtualized());
    assert!(adapter_type.compute_only());

    let query_info = D3dkmtQueryAdapterInfo {
        adapter: D3dkmtHandle::new(0x10),
        info_type: KMTQAITYPE_ADAPTERTYPE,
        private_data: 0x7fff_1234_5678,
        private_data_size: 4,
        _pad: 0,
    };
    assert_eq!(
        D3dkmtQueryAdapterInfo::from_bytes(&query_info.to_bytes()).unwrap(),
        query_info
    );

    let query_mem = D3dkmtQueryVideoMemoryInfo {
        process: 0,
        adapter: D3dkmtHandle::new(0x10),
        memory_segment_group: D3DKMT_MEMORY_SEGMENT_GROUP_LOCAL,
        budget: 32 << 30,
        current_usage: 1 << 30,
        current_reservation: 512 << 20,
        available_for_reservation: 16 << 30,
        physical_adapter_index: 0,
        _pad: 0,
    };
    assert_eq!(
        D3dkmtQueryVideoMemoryInfo::from_bytes(&query_mem.to_bytes()).unwrap(),
        query_mem
    );

    let escape = D3dkmtEscape {
        adapter: D3dkmtHandle::new(1),
        device: D3dkmtHandle::new(2),
        escape_type: D3DKMT_ESCAPE_DRIVERPRIVATE,
        flags: D3DDDI_ESCAPE_FLAG_HARDWARE_ACCESS,
        priv_drv_data: 0xdead_beef_cafe_babe,
        priv_drv_data_size: 64,
        context: D3dkmtHandle::new(3),
    };
    assert_eq!(
        D3dkmtEscape::from_bytes(&escape.to_bytes()).unwrap(),
        escape
    );

    let enum_adapters = D3dkmtEnumAdapters3 {
        filter: D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_COMPUTE_ONLY,
        adapter_count: 2,
        reserved: 0,
        adapters: 0x7f00_0000_1000,
    };
    assert_eq!(
        D3dkmtEnumAdapters3::from_bytes(&enum_adapters.to_bytes()).unwrap(),
        enum_adapters
    );

    let feature = D3dkmtIsFeatureEnabled {
        adapter: D3dkmtHandle::new(7),
        feature_id: DXGK_FEATURE_HWSCH,
        result: DxgkIsFeatureEnabledResult {
            version: 1,
            flags: 0b1111,
        },
    };
    let decoded_feature = D3dkmtIsFeatureEnabled::from_bytes(&feature.to_bytes()).unwrap();
    assert_eq!(decoded_feature, feature);
    assert!(decoded_feature.result.enabled());
    assert!(decoded_feature.result.known_feature());
    assert!(decoded_feature.result.supported_by_driver());
    assert!(decoded_feature.result.supported_on_config());
}

#[test]
fn dxg_wire_structs_reject_short_buffers() {
    let zeros = [0u8; 64];
    macro_rules! assert_short {
        ($ty:ty) => {
            assert_eq!(
                <$ty>::from_bytes(&zeros[..<$ty>::WIRE_LEN - 1]),
                Err(DxgError::BufferTooShort {
                    expected: <$ty>::WIRE_LEN,
                    actual: <$ty>::WIRE_LEN - 1,
                })
            );
        };
    }

    assert_short!(WinLuid);
    assert_short!(D3dkmtAdapterInfo);
    assert_short!(D3dkmtOpenAdapterFromLuid);
    assert_short!(D3dkmtCloseAdapter);
    assert_short!(D3dkmtCreateDevice);
    assert_short!(D3dkmtDestroyDevice);
    assert_short!(D3dkmtAdapterType);
    assert_short!(D3dkmtQueryAdapterInfo);
    assert_short!(D3dkmtQueryVideoMemoryInfo);
    assert_short!(D3dkmtEscape);
    assert_short!(D3dkmtEnumAdapters3);
    assert_short!(D3dkmtIsFeatureEnabled);
}
