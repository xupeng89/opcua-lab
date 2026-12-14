use open62541_sys::UA_EnumDescription;

use crate::{DataType as _, ua};

crate::data_type!(EnumDescription);

impl EnumDescription {
    // TODO: Find abstraction for `built_in_type`.
    pub(crate) fn new(
        data_type_id: ua::NodeId,
        name: ua::QualifiedName,
        definition: ua::EnumDefinition,
        built_in_type: u8,
    ) -> Self {
        Self(UA_EnumDescription {
            dataTypeId: data_type_id.into_raw(),
            name: name.into_raw(),
            enumDefinition: definition.into_raw(),
            builtInType: built_in_type,
        })
    }

    /// Creates an enumeration description (built-in type Int32).
    ///
    /// Registering it with `Server::add_data_type_from_description` makes the
    /// custom enumeration known to the server: values can be read/written and
    /// the `DataTypeDefinition` attribute becomes available to clients.
    #[must_use]
    pub fn new_enumeration(
        data_type_id: ua::NodeId,
        name: ua::QualifiedName,
        definition: ua::EnumDefinition,
    ) -> Self {
        // open62541 expects the built-in Variant type id: UA_TYPES_INT32 + 1.
        let built_in_type = (open62541_sys::UA_TYPES_INT32 as u8) + 1;
        Self::new(data_type_id, name, definition, built_in_type)
    }

    #[must_use]
    pub fn data_type_id(&self) -> &ua::NodeId {
        ua::NodeId::raw_ref(&self.0.dataTypeId)
    }

    #[must_use]
    pub fn name(&self) -> &ua::QualifiedName {
        ua::QualifiedName::raw_ref(&self.0.name)
    }

    #[must_use]
    pub fn enum_definition(&self) -> &ua::EnumDefinition {
        ua::EnumDefinition::raw_ref(&self.0.enumDefinition)
    }

    // TODO: Encapsulate in better return type.
    #[expect(dead_code, reason = "unused for now")]
    #[must_use]
    pub(crate) const fn built_in_type(&self) -> u8 {
        self.0.builtInType
    }
}
