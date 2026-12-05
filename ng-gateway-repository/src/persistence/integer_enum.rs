//! Integer encodings kept by SQLite records independently of the domain types.

use ng_gateway_domain::enums::{
    common::{
        AccessMode as DomainAccessMode, CollectionType as DomainCollectionType,
        DataPointType as DomainDataPointType, OsArch as DomainOsArch, OsType as DomainOsType,
        ReportType as DomainReportType, SourceType as DomainSourceType, Status as DomainStatus,
    },
    menu::MenuType as DomainMenuType,
    role::RoleType as DomainRoleType,
};
use ng_gateway_models::value::data_type::DataType as ModelDataType;
use sea_orm::{DeriveActiveEnum, EnumIter};
use serde_repr::{Deserialize_repr, Serialize_repr};

macro_rules! stored_integer {
    ($(#[$enum_attribute:meta])* $stored:ident as $domain:ident {
        $($(#[$attribute:meta])* $variant:ident = $value:tt),+ $(,)?
    }) => {
        $(#[$enum_attribute])*
        #[derive(
            Debug, Clone, PartialEq, Eq, EnumIter, DeriveActiveEnum, Serialize_repr, Deserialize_repr,
        )]
        #[sea_orm(rs_type = "i16", db_type = "SmallInteger")]
        #[repr(i16)]
        pub enum $stored {
            $($(#[$attribute])* $variant = $value),+
        }

        impl From<$domain> for $stored {
            fn from(value: $domain) -> Self {
                match value {
                    $($domain::$variant => Self::$variant),+
                }
            }
        }

        impl From<$stored> for $domain {
            fn from(value: $stored) -> Self {
                match value {
                    $($stored::$variant => Self::$variant),+
                }
            }
        }
    };
}

stored_integer! {
    #[derive(Copy)]
    Status as DomainStatus { Enabled = 0, Disabled = 1 }
}

stored_integer! {
    #[derive(Copy)]
    CollectionType as DomainCollectionType { Report = 0, Collection = 1 }
}

stored_integer! {
    #[derive(Copy)]
    ReportType as DomainReportType { Change = 0, Always = 1 }
}

stored_integer! {
    #[derive(Copy)]
    DataType as ModelDataType {
        Boolean = 0,
        Int8 = 1,
        UInt8 = 2,
        Int16 = 3,
        UInt16 = 4,
        Int32 = 5,
        UInt32 = 6,
        Int64 = 7,
        UInt64 = 8,
        Float32 = 9,
        Float64 = 10,
        String = 11,
        Binary = 12,
        Timestamp = 13,
        Int128 = 14,
    }
}

stored_integer! {
    #[derive(Copy)]
    AccessMode as DomainAccessMode { Read = 0, Write = 1, ReadWrite = 2 }
}

stored_integer! {
    #[derive(Copy)]
    DataPointType as DomainDataPointType { Attribute = 0, Telemetry = 1 }
}

stored_integer! {
    #[derive(Copy)]
    SourceType as DomainSourceType { BuiltIn = 0, Custom = 1 }
}

stored_integer! {
    #[derive(Copy)]
    OsType as DomainOsType { Windows = 0, Linux = 1, Mac = 2, Unknown = 3 }
}

stored_integer! {
    #[derive(Copy)]
    OsArch as DomainOsArch { X86_64 = 0, Arm64 = 1, Arm = 2, Unknown = 3 }
}

stored_integer! {
    #[derive(Default)]
    MenuType as DomainMenuType {
        Directory = 0,
        #[default]
        Menu = 1,
    }
}

stored_integer! {
    #[derive(Copy)]
    RoleType as DomainRoleType { BuiltIn = 0, Custom = 1 }
}
