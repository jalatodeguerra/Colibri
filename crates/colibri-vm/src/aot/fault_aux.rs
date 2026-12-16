//! What the `aux` of a compiled fault record is, for the panic message of the interpreter that
//! stands for it (shared by the differential runner and the in-process comparison).

use colibri_rt_abi::{FAULT_BOUNDS, FAULT_INTRINSIC, FAULT_PANIC};

/// The `aux` the interpreter's panic stands for, as compiled code writes it (the module
/// documentation of `lower` and `colibri_rt_abi::Fault`).
pub(super) fn expected_aux(code: u32, message: &str, literals: &[String]) -> Result<i64, String> {
    let num_before =
        |text: &str| -> Option<i64> { text.trim_end().rsplit(' ').next()?.parse::<i64>().ok() };
    let num_after = |text: &str, key: &str| -> Option<u64> {
        let at = text.find(key)? + key.len();
        let digits: String = text[at..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().ok()
    };
    match code {
        FAULT_BOUNDS => {
            let at = message
                .find(" out of bounds")
                .ok_or_else(|| format!("a bounds panic of another shape: {message}"))?;
            let index = num_before(&message[..at])
                .ok_or_else(|| format!("no index in the bounds panic: {message}"))?;
            let len = num_after(message, " of length ")
                .ok_or_else(|| format!("no length in the bounds panic: {message}"))?;
            let ix = index.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as u32;
            Ok(((len.min(u64::from(u32::MAX)) << 32) | u64::from(ix)) as i64)
        }
        FAULT_INTRINSIC => {
            // A bulk operation of buffers of different lengths names both; the others (`clamp`,
            // `pow`) have no `aux`.
            match (
                num_after(message, "this one has "),
                num_after(message, "elements and the other "),
            ) {
                (Some(d), Some(s)) => {
                    Ok(((d.min(u64::from(u32::MAX)) << 32) | s.min(u64::from(u32::MAX))) as i64)
                }
                _ => Ok(0),
            }
        }
        FAULT_PANIC | colibri_rt_abi::FAULT_ASSERT => literals
            .iter()
            .position(|l| l == message)
            .map(|i| i as i64)
            .ok_or_else(|| format!("the message `{message}` is not in the table of literals")),
        _ => Ok(0),
    }
}
