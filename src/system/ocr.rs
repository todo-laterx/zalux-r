use objc2::AnyThread;
use objc2_foundation::{NSArray, NSData, NSDictionary};
use objc2_vision::{VNImageRequestHandler, VNRecognizeTextRequest, VNRequest};

pub fn recognize(bytes: &[u8]) -> Result<String, String> {
    let request = VNRecognizeTextRequest::new();
    let handler = VNImageRequestHandler::initWithData_options(
        VNImageRequestHandler::alloc(),
        &NSData::with_bytes(bytes),
        &NSDictionary::new(),
    );
    handler
        .performRequests_error(&NSArray::<VNRequest>::from_slice(&[&request]))
        .map_err(|err| err.to_string())?;
    let mut lines = Vec::new();
    if let Some(results) = request.results() {
        for observation in results.iter() {
            if let Some(candidate) = observation.topCandidates(1).firstObject() {
                lines.push(candidate.string().to_string());
            }
        }
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_invoice_text_in_order() {
        let image = include_bytes!("../../tests/fixtures/ocr-invoice.png");
        assert_eq!(recognize(image).unwrap(), "Hóa đơn\n125.000 VND");
    }
}
