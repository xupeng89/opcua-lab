use open62541_sys::UA_MonitoringMode;

use crate::{DataType as _, UaIterExt as _, ua};

crate::data_type!(SetMonitoringModeRequest);

impl SetMonitoringModeRequest {
    #[must_use]
    pub const fn with_subscription_id(mut self, subscription_id: ua::SubscriptionId) -> Self {
        self.0.subscriptionId = subscription_id.as_id().as_u32();
        self
    }

    /// Sets the monitoring mode to apply to every monitored item ID in the request.
    #[must_use]
    pub fn with_monitoring_mode(mut self, monitoring_mode: ua::MonitoringMode) -> Self {
        self.0.monitoringMode = UA_MonitoringMode(monitoring_mode.as_u32());
        self
    }

    /// Sets the monitored item IDs (raw server-assigned IDs) to update.
    #[must_use]
    pub fn with_monitored_item_ids(mut self, monitored_item_ids: &[u32]) -> Self {
        monitored_item_ids
            .iter()
            .copied()
            .map(ua::UInt32::new)
            .collect_ua_array()
            .move_into_raw(
                &mut self.0.monitoredItemIdsSize,
                &mut self.0.monitoredItemIds,
            );
        self
    }
}

impl crate::ServiceRequest for SetMonitoringModeRequest {
    type Response = ua::SetMonitoringModeResponse;

    fn request_header(&self) -> &ua::RequestHeader {
        ua::RequestHeader::raw_ref(&self.0.requestHeader)
    }

    fn request_header_mut(&mut self) -> &mut ua::RequestHeader {
        ua::RequestHeader::raw_mut(&mut self.0.requestHeader)
    }
}