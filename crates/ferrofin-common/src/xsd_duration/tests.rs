//! The two `TimeSpan` texts: `XmlConvert.ToString(TimeSpan)`'s output and
//! `XmlConvert.ToTimeSpan`'s reading, against .NET's values.

use rstest::rstest;

use super::{from_xsd, to_xsd};

/// `XmlConvert.ToString` of each `TimeSpan`.
#[rstest]
#[case("00:00:00", "PT0S")]
#[case("00:15:00", "PT15M")]
#[case("06:00:00", "PT6H")]
#[case("01:02:03", "PT1H2M3S")]
#[case("1.00:00:00", "P1D")]
#[case("1.02:03:04.5000000", "P1DT2H3M4.5S")]
#[case("00:00:00.0000001", "PT0.0000001S")]
#[case("-00:15:00", "-PT15M")]
fn a_timespan_is_written_as_xmlconvert_writes_it(#[case] constant: &str, #[case] xsd: &str) {
    assert_eq!(to_xsd(constant).as_deref(), Some(xsd));
    assert_eq!(from_xsd(xsd).as_deref(), Some(constant));
}

/// `XmlConvert.ToTimeSpan` reads more than it writes: whitespace, zero
/// components, years of 365 days and months of 30, a long fraction cut to
/// ticks.
#[rstest]
#[case(" PT15M ", "00:15:00")]
#[case("P0DT0H15M0S", "00:15:00")]
#[case("PT90M", "01:30:00")]
#[case("P1Y", "365.00:00:00")]
#[case("P1M", "30.00:00:00")]
#[case("PT1.123456789S", "00:00:01.1234567")]
fn xmlconvert_readings_are_accepted(#[case] xsd: &str, #[case] constant: &str) {
    assert_eq!(from_xsd(xsd).as_deref(), Some(constant));
}

/// What either side refuses.
#[rstest]
#[case("")]
#[case("P")]
#[case("PT")]
#[case("15M")]
#[case("PT15")]
#[case("P1H")]
#[case("PT1S2M")]
#[case("PT1.S")]
#[case("00:15:00")]
fn xmlconvert_refusals_are_refused(#[case] xsd: &str) {
    assert_eq!(from_xsd(xsd), None);
}

#[rstest]
#[case("")]
#[case("15")]
#[case("24:00:00")]
#[case("00:60:00")]
#[case("00:00:00.12345678")]
#[case("PT15M")]
fn constant_format_refusals_are_refused(#[case] constant: &str) {
    assert_eq!(to_xsd(constant), None);
}
