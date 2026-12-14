use crate::{DataType as _, UaIterExt as _, ua};

impl super::VariableAttributes {
    #[must_use]
    pub fn with_data_type(mut self, data_type: &ua::NodeId) -> Self {
        data_type.clone_into_raw(&mut self.0.dataType);
        self.0.specifiedAttributes |= ua::SpecifiedAttributes::DATATYPE.as_u32();
        self
    }

    #[must_use]
    pub const fn with_value_rank(mut self, rank: i32) -> Self {
        self.0.valueRank = rank;
        self.0.specifiedAttributes |= ua::SpecifiedAttributes::VALUERANK.as_u32();
        self
    }

    #[must_use]
    pub fn with_array_dimensions(mut self, array_dimensions: &[u32]) -> Self {
        array_dimensions
            .iter()
            .copied()
            .map(ua::UInt32::new)
            .collect_ua_array()
            .move_into_raw(&mut self.0.arrayDimensionsSize, &mut self.0.arrayDimensions);
        self.0.specifiedAttributes |= ua::SpecifiedAttributes::ARRAYDIMENSIONS.as_u32();
        self
    }

    #[must_use]
    pub const fn with_access_level(mut self, access_level: &ua::AccessLevelType) -> Self {
        self.0.accessLevel = access_level.as_u8();
        self.0.specifiedAttributes |= ua::SpecifiedAttributes::ACCESSLEVEL.as_u32();
        self
    }
}


impl super::VariableTypeAttributes {
    /// Sets the DataType attribute of a VariableType node.
    #[must_use]
    pub fn with_data_type(mut self, data_type: &ua::NodeId) -> Self {
        data_type.clone_into_raw(&mut self.0.dataType);
        self.0.specifiedAttributes |= ua::SpecifiedAttributes::DATATYPE.as_u32();
        self
    }

    /// Sets the ValueRank attribute of a VariableType node.
    #[must_use]
    pub const fn with_value_rank(mut self, rank: i32) -> Self {
        self.0.valueRank = rank;
        self.0.specifiedAttributes |= ua::SpecifiedAttributes::VALUERANK.as_u32();
        self
    }

    /// Sets the ArrayDimensions attribute of a VariableType node.
    #[must_use]
    pub fn with_array_dimensions(mut self, array_dimensions: &[u32]) -> Self {
        array_dimensions
            .iter()
            .copied()
            .map(ua::UInt32::new)
            .collect_ua_array()
            .move_into_raw(&mut self.0.arrayDimensionsSize, &mut self.0.arrayDimensions);
        self.0.specifiedAttributes |= ua::SpecifiedAttributes::ARRAYDIMENSIONS.as_u32();
        self
    }
}

impl super::ObjectTypeAttributes {
    /// Sets the IsAbstract attribute of an ObjectType node.
    #[must_use]
    pub const fn with_is_abstract(mut self, is_abstract: bool) -> Self {
        self.0.isAbstract = is_abstract;
        self.0.specifiedAttributes |= ua::SpecifiedAttributes::ISABSTRACT.as_u32();
        self
    }
}

impl super::VariableTypeAttributes {
    /// Sets the IsAbstract attribute of a VariableType node.
    #[must_use]
    pub const fn with_is_abstract(mut self, is_abstract: bool) -> Self {
        self.0.isAbstract = is_abstract;
        self.0.specifiedAttributes |= ua::SpecifiedAttributes::ISABSTRACT.as_u32();
        self
    }
}
