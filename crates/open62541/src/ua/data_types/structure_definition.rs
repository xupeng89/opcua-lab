use crate::{DataType, ua};

crate::data_type!(StructureDefinition);

impl StructureDefinition {
    /// Creates a plain structure definition (no optional fields / unions).
    #[must_use]
    pub fn new(
        fields: ua::Array<ua::StructureField>,
        default_encoding_id: ua::NodeId,
        base_data_type: ua::NodeId,
    ) -> Self {
        let (fields_size, fields) = fields.into_raw_parts();
        // SAFETY: `UA_StructureDefinition` owns the field array; ownership moves into the wrapper
        // which releases it again with `UA_clear()` on drop.
        unsafe {
            <Self as crate::DataType>::from_raw(open62541_sys::UA_StructureDefinition {
                defaultEncodingId: crate::DataType::into_raw(default_encoding_id),
                baseDataType: crate::DataType::into_raw(base_data_type),
                structureType: open62541_sys::UA_StructureType::UA_STRUCTURETYPE_STRUCTURE,
                fieldsSize: fields_size,
                fields,
            })
        }
    }

    /// Clones the field list without taking ownership from the definition.
    #[must_use]
    pub fn cloned_fields(&self) -> Vec<ua::StructureField> {
        if self.0.fields.is_null() || self.0.fieldsSize == 0 {
            return Vec::new();
        }
        // SAFETY: `fields` points to `fieldsSize` valid entries owned by the definition.
        let slice = unsafe { std::slice::from_raw_parts(self.0.fields, self.0.fieldsSize) };
        slice
            .iter()
            .map(|raw| <ua::StructureField as crate::DataType>::clone_raw(raw))
            .collect()
    }

    #[must_use]
    pub fn default_encoding_id(&self) -> &ua::NodeId {
        ua::NodeId::raw_ref(&self.0.defaultEncodingId)
    }

    #[must_use]
    pub fn base_data_type(&self) -> &ua::NodeId {
        ua::NodeId::raw_ref(&self.0.baseDataType)
    }

    #[must_use]
    pub fn structure_type(&self) -> &ua::StructureType {
        ua::StructureType::raw_ref(&self.0.structureType)
    }

    #[must_use]
    pub fn fields(&self) -> Option<ua::Array<ua::StructureField>> {
        // TODO: Adjust signature to return non-owned value instead.
        ua::Array::from_raw_parts(self.0.fieldsSize, self.0.fields)
    }

    #[must_use]
    pub fn into_description(
        self,
        data_type_id: ua::NodeId,
        name: ua::QualifiedName,
    ) -> ua::StructureDescription {
        ua::StructureDescription::new(data_type_id, name, self)
    }
}
