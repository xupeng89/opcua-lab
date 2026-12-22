use crate::{DataType as _, ServiceResponse, ua};

crate::data_type!(SetMonitoringModeResponse);

impl SetMonitoringModeResponse {
    /// Per-monitored-item status codes, in the same order as the request IDs.
    #[must_use]
    pub fn results(&self) -> Vec<ua::StatusCode> {
        if self.0.resultsSize == 0 || self.0.results.is_null() {
            return Vec::new();
        }
        // SAFETY: `results` points to `resultsSize` status codes owned by the response.
        let raw = unsafe { std::slice::from_raw_parts(self.0.results, self.0.resultsSize) };
        raw.iter()
            .map(|&code| ua::StatusCode::new(code))
            .collect()
    }
}

impl ServiceResponse for SetMonitoringModeResponse {
    type Request = ua::SetMonitoringModeRequest;

    fn response_header(&self) -> &ua::ResponseHeader {
        ua::ResponseHeader::raw_ref(&self.0.responseHeader)
    }
}