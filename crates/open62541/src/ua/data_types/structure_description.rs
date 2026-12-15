use open62541_sys::UA_StructureDescription;

use crate::{DataType as _, ua};

crate::data_type!(StructureDescription);

impl StructureDescription {
    pub(crate) fn new(
        data_type_id: ua::NodeId,
        name: ua::QualifiedName,
        definition: ua::StructureDefinition,
    ) -> Self {
        Self(UA_StructureDescription {
            dataTypeId: data_type_id.into_raw(),
            name: name.into_raw(),
            structureDefinition: definition.into_raw(),
        })
    }

    /// Creates a structure description for registration via
    /// `Server::add_data_type_from_description`.
    #[must_use]
    pub fn new_structure(
        data_type_id: ua::NodeId,
        name: ua::QualifiedName,
        definition: ua::StructureDefinition,
    ) -> Self {
        Self::new(data_type_id, name, definition)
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
    pub fn structure_definition(&self) -> &ua::StructureDefinition {
        ua::StructureDefinition::raw_ref(&self.0.structureDefinition)
    }
}
