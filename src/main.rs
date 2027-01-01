mod opts;
mod oximeter;


use std::time::{Duration as StdDuration, Instant};

use clap::Clap;
use chrono::{Duration, NaiveDate, NaiveDateTime, Local};
use hidapi::{HidApi, HidDevice};
use oximeter::RecordingMode;

use crate::opts::{Opts, Subcommand};
use crate::oximeter::{
    calculate_checksum, CommandCode, CommandQueue, INIT_BYTESTRING, is_checksum_ok,
    PropertyCode, receive_from_oximeter, receive_from_oximeter_timeout, send_to_oximeter,
};


fn handle_live(oxdev: &HidDevice, mut queue: &mut CommandQueue, stream_curve: bool, debug_protocol: bool) {
    // standard output carries the CSV data, so diagnostics go to standard error
    let log_protocol = |message: &str| {
        if debug_protocol {
            eprintln!("{}", message);
        }
    };

    // enable data streaming
    let mut enable_streaming = Vec::with_capacity(3);
    enable_streaming.push(CommandCode::LiveDataCommand.into());
    // 0x00: also stream curve (ensures that the values arrive on time)
    // 0x01: no curve (the Pulox PO-900 sends no live data while the curve is streamed)
    enable_streaming.push(if stream_curve { 0x00 } else { 0x01 });
    enable_streaming.push(calculate_checksum(&enable_streaming));
    send_to_oximeter(&oxdev, &enable_streaming)
        .expect("failed to enable streaming on oximeter");

    println!("timestamp,pulse,spo2");

    // read, read, read
    let mut keepalive_counter: usize = 0;
    loop {
        receive_from_oximeter(&oxdev, &mut queue)
            .expect("failed to receive live data");

        while let Some(command) = queue.dequeue_command() {
            log_protocol(&format!("command: {:?}", command));
            if !is_checksum_ok(&command) {
                // ignore it
                log_protocol("checksum error");
                continue;
            }
            if command.len() < 2 {
                // too short for our purposes
                log_protocol("too short");
                continue;
            }
            if command[0] != CommandCode::LiveDataResponse.into() {
                // not what we're looking for
                log_protocol("not live data");
                continue;
            }
            if command[1] != 0x01 {
                // not the current readings
                log_protocol("not current readings");
                continue;
            }
            if command.len() < 8 {
                // not the correct length for current readings
                log_protocol("not correct length");
                continue;
            }

            // it's the current readings!
            let timestamp = Local::now();
            let pulse = command[3];
            let spo2 = command[4];
            println!("{},{},{}", timestamp.format("%Y-%m-%d %H:%M:%S"), pulse, spo2);
        }

        // send a keepalive every 8 messages
        keepalive_counter += 1;
        if keepalive_counter == 8 {
            let mut keepalive = Vec::with_capacity(2);
            keepalive.push(CommandCode::KeepAliveCommand.into());
            keepalive.push(calculate_checksum(&keepalive));
            send_to_oximeter(&oxdev, &enable_streaming)
                .expect("failed to send keepalive to oximeter");

            keepalive_counter = 0;
        }
    };
}

/// How long to wait for a response while listing or reading recorded files.
const FILE_TIMEOUT: StdDuration = StdDuration::from_secs(5);

/// A recording stored on the oximeter.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Recording {
    index: usize,
    start_time: NaiveDateTime,
    /// Length in seconds; there is one pair of values per second.
    length: usize,
}

fn fail(message: &str) -> ! {
    eprintln!("{}", message);
    std::process::exit(1);
}

/// Appends the checksum to the command and sends it.
fn send_command(oxdev: &HidDevice, command: &[u8]) {
    let mut bytes = command.to_vec();
    bytes.push(calculate_checksum(command));
    if let Err(e) = send_to_oximeter(oxdev, &bytes) {
        fail(&format!("failed to send command to oximeter: {}", e));
    }
}

/// Waits for a response which `parse` accepts. Ends the program if none arrives in time.
fn wait_for<T>(
    oxdev: &HidDevice, queue: &mut CommandQueue, what: &str, mut parse: impl FnMut(&[u8]) -> Option<T>,
) -> T {
    let deadline = Instant::now() + FILE_TIMEOUT;
    loop {
        while let Some(response) = queue.dequeue_command() {
            if response.is_empty() || !is_checksum_ok(&response) {
                continue;
            }
            if let Some(value) = parse(&response) {
                return value;
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.as_millis() == 0 {
            fail(&format!("the oximeter did not send the {} in time", what));
        }
        if let Err(e) = receive_from_oximeter_timeout(oxdev, queue, remaining.as_millis() as i32) {
            fail(&format!("failed to receive the {}: {}", what, e));
        }
    }
}

/// Decodes year (since 2000), month, day, hour, minute and second.
fn parse_start_time(bytes: &[u8]) -> Option<NaiveDateTime> {
    NaiveDate::from_ymd_opt((bytes[0] as i32) + 2000, bytes[1] as u32, bytes[2] as u32)?
        .and_hms_opt(bytes[3] as u32, bytes[4] as u32, bytes[5] as u32)
}

/// Decodes a three-byte length. The topmost bit of each byte is not set, so shift by units of 7.
fn parse_length(bytes: &[u8]) -> usize {
    (bytes[0] as usize) | ((bytes[1] as usize) << 7) | ((bytes[2] as usize) << 14)
}

fn parse_auto_header(response: &[u8]) -> Option<Recording> {
    if response[0] != CommandCode::AdvanceAndShowAutoRecordedFileHeaderResponse.into() || response.len() != 21 {
        return None;
    }
    Some(Recording {
        index: response[3] as usize,
        start_time: parse_start_time(&response[4..10])?,
        length: parse_length(&response[10..13]),
    })
}

/// Returns `None` if this is a different response and `Some(None)` if there is no recording.
fn parse_manual_metadata(response: &[u8]) -> Option<Option<Recording>> {
    if response[0] != CommandCode::ManuallyRecordedFileMetadataResponse.into() || response.len() != 14 {
        return None;
    }
    let length = parse_length(&response[10..13]);
    if length == 0 {
        return Some(None);
    }
    let start_time = parse_start_time(&response[2..8])?;
    Some(Some(Recording { index: 1, start_time, length }))
}

/// Decodes one kind of value (SpO2 or pulse) of an automatically recorded file.
struct AutoDecoder {
    values: Vec<u8>,
    length: usize,
    base_value: u8,
    base_value_top_nibble: bool,
}
impl AutoDecoder {
    fn new(length: usize) -> Self {
        Self { values: Vec::with_capacity(length), length, base_value: 0, base_value_top_nibble: false }
    }

    fn is_done(&self) -> bool {
        self.values.len() >= self.length
    }

    fn add_report(&mut self, response: &[u8]) {
        // since the top bit may not be set except at the beginning of a command,
        // the sign bits for the top nibbles have been moved to the front
        let sign_bits
            = (response[5] as u32)
            | ((response[6] as u32) << 7)
            | ((response[7] as u32) << 14)
            ;

        for (i, b) in response[8..29].iter().enumerate() {
            if self.is_done() {
                // the rest is padding
                break;
            }

            // top nibble needs the additional bit from the sign_bits; bottom nibble does not
            let mut top_nibble = (*b >> 4) & 0x0F;
            if sign_bits & (1 << i) != 0 {
                top_nibble |= 0b1000;
            }
            let bottom_nibble = *b & 0x0F;

            if top_nibble != 0x0F {
                // the nibbles are (downward) deltas from the current base value
                self.values.push(self.base_value - top_nibble);
                if bottom_nibble != 0x0F {
                    // 0x0F is invalid
                    self.values.push(self.base_value - bottom_nibble);
                }
            } else if self.base_value_top_nibble {
                // second half of a new base value; this does not generate a value
                self.base_value |= bottom_nibble;
                self.base_value_top_nibble = false;
            } else if bottom_nibble == 0x0F {
                // invalid values
                self.values.push(0xFF);
                self.values.push(0xFF);
            } else {
                // first half of a new base value; this does not generate a value
                self.base_value = bottom_nibble << 4;
                self.base_value_top_nibble = true;
            }
        }

        // two values may have been added when only one was missing
        self.values.truncate(self.length);
    }
}

/// Decodes the 27 values in one response with manually recorded data.
fn decode_manual_report(response: &[u8]) -> Vec<u8> {
    // once more, the topmost bits have been "outsourced"
    let signs = (response[3] as u16) | ((response[4] as u16) << 7);

    // the signs also contain the sign for the value byte
    let mut value_byte = response[5];
    if signs & 1 != 0 {
        value_byte |= 0b1000_0000;
    }

    // this base value is also part of the output!
    let mut values = vec![value_byte];

    for (i, b) in response[6..19].iter().enumerate() {
        // take top nibble sign from signs
        let mut top_nibble = (*b >> 4) & 0x0F;
        // (adding 1 to the left-shift because 0 is used for the initial value byte)
        if signs & (1 << (i + 1)) != 0 {
            top_nibble |= 0b1000;
        }
        let bottom_nibble = *b & 0x0F;

        for nibble in [top_nibble, bottom_nibble] {
            // TODO: handle 0xF nibble as an invalid value
            if nibble == 0xF {
                value_byte = 0xFF;
            } else if nibble & 0b1000 != 0 {
                // subtract from base value
                value_byte -= nibble & 0b0111;
            } else {
                // add to base value
                value_byte += nibble & 0b0111;
            }

            values.push(value_byte);
        }
    }

    values
}

fn read_recording_mode(oxdev: &HidDevice, queue: &mut CommandQueue) -> RecordingMode {
    send_command(oxdev, &[CommandCode::ReadPropertyCommand.into(), PropertyCode::RecordingMode.into()]);
    wait_for(oxdev, queue, "recording mode", |response| {
        if response[0] != CommandCode::ReadPropertyResponse.into() || response.len() != 5 {
            return None;
        }
        if response[1] != PropertyCode::RecordingMode.into() {
            return None;
        }
        Some(RecordingMode::from((response[2] as u16) | ((response[3] as u16) << 7)))
    })
}

fn read_auto_recordings(oxdev: &HidDevice, queue: &mut CommandQueue) -> Vec<Recording> {
    send_command(oxdev, &[CommandCode::GetAuxiliaryDataCommand.into(), PropertyCode::AutoRecordedFiles.into()]);
    let file_count = wait_for(oxdev, queue, "number of files", |response| {
        if response[0] != CommandCode::GetAuxiliaryDataResponse.into() || response.len() < 6 {
            return None;
        }
        // topmost bit is not set, so shift up by 7
        let pulse_count = (response[2] as usize) | ((response[3] as usize) << 7);
        let spo2_count = (response[4] as usize) | ((response[5] as usize) << 7);
        Some(pulse_count.min(spo2_count))
    });

    let mut recordings: Vec<Recording> = Vec::with_capacity(file_count);
    while recordings.len() < file_count {
        // advance by 1 and show the header
        send_command(oxdev, &[CommandCode::AdvanceAndShowAutoRecordedFileHeaderCommand.into(), 0x01]);
        let recording = wait_for(oxdev, queue, "file header", parse_auto_header);
        if recordings.iter().any(|r| r.index == recording.index) {
            // going around in circles
            eprintln!("warning: the oximeter reports {} files but only shows {}", file_count, recordings.len());
            break;
        }
        recordings.push(recording);
    }
    recordings.sort_by_key(|r| r.index);
    recordings
}

fn read_manual_recordings(oxdev: &HidDevice, queue: &mut CommandQueue) -> Vec<Recording> {
    // there is only one file
    send_command(oxdev, &[CommandCode::ManuallyRecordedFileMetadataCommand.into(), 0x00]);
    wait_for(oxdev, queue, "file metadata", parse_manual_metadata)
        .into_iter()
        .collect()
}

fn read_recordings(oxdev: &HidDevice, queue: &mut CommandQueue, mode: RecordingMode) -> Vec<Recording> {
    match mode {
        RecordingMode::Automatic => read_auto_recordings(oxdev, queue),
        RecordingMode::Manual => read_manual_recordings(oxdev, queue),
        RecordingMode::Other(o) => fail(&format!("unknown recording mode {}", o)),
    }
}

/// Reads the values of an automatically recorded file. `kind` is 1 for SpO2 and 2 for pulse.
fn read_auto_values(oxdev: &HidDevice, queue: &mut CommandQueue, recording: &Recording, kind: u8) -> Vec<u8> {
    send_command(oxdev, &[
        CommandCode::ReadAutoRecordedFileCommand.into(),
        0x04, // unknown constant
        kind,
        0x01, // unknown constant
        recording.index as u8,
        0x00,
        0x00,
        0x00,
    ]);

    let mut decoder = AutoDecoder::new(recording.length);
    while !decoder.is_done() {
        wait_for(oxdev, queue, "recorded data", |response| {
            if response[0] != CommandCode::ReadAutoRecordedFileResponse.into() || response.len() != 30 {
                return None;
            }
            if response[2] != kind {
                return None;
            }
            decoder.add_report(response);
            Some(())
        });
    }
    decoder.values
}

fn read_manual_values(
    oxdev: &HidDevice, queue: &mut CommandQueue, recording: &Recording, command: CommandCode, expected: CommandCode,
) -> Vec<u8> {
    // round length down to a multiple of 27
    let length = recording.length / 27 * 27;

    send_command(oxdev, &[command.into(), 0x00, 0x00, 0x00]);

    let mut values = Vec::with_capacity(length);
    while values.len() < length {
        values.extend(wait_for(oxdev, queue, "recorded data", |response| {
            if response[0] != expected.into() || response.len() != 20 {
                return None;
            }
            Some(decode_manual_report(response))
        }));
    }
    values
}

fn handle_list_files(oxdev: &HidDevice, queue: &mut CommandQueue) {
    let mode = read_recording_mode(oxdev, queue);
    let recordings = read_recordings(oxdev, queue, mode);
    if recordings.is_empty() {
        eprintln!("no files recorded");
        return;
    }

    println!("file  start                duration");
    for recording in &recordings {
        println!("{}", format_recording(recording));
    }
}

fn format_recording(recording: &Recording) -> String {
    format!(
        "{:>4}  {}  {:02}:{:02}:{:02}",
        recording.index, recording.start_time.format("%Y-%m-%d %H:%M:%S"),
        recording.length / 3600, recording.length / 60 % 60, recording.length % 60,
    )
}

fn handle_read_file(oxdev: &HidDevice, queue: &mut CommandQueue, file_index: usize) {
    let mode = read_recording_mode(oxdev, queue);
    let recordings = read_recordings(oxdev, queue, mode);
    let recording = match recordings.iter().find(|r| r.index == file_index) {
        Some(r) => r,
        None => fail(&format!("file {} does not exist; use list-files to see the recorded files", file_index)),
    };

    let (pulse_values, spo2_values) = if mode == RecordingMode::Automatic {
        let spo2_values = read_auto_values(oxdev, queue, recording, 1);
        let pulse_values = read_auto_values(oxdev, queue, recording, 2);
        (pulse_values, spo2_values)
    } else {
        let pulse_values = read_manual_values(
            oxdev, queue, recording,
            CommandCode::ReadPulseFromManuallyRecordedFileCommand,
            CommandCode::ReadPulseFromManuallyRecordedFileResponse,
        );
        let spo2_values = read_manual_values(
            oxdev, queue, recording,
            CommandCode::ReadOxygenFromManuallyRecordedFileCommand,
            CommandCode::ReadOxygenFromManuallyRecordedFileResponse,
        );
        (pulse_values, spo2_values)
    };

    // merge the values and output as CSV
    let mut cur_time = recording.start_time;
    println!("timestamp,pulse,spo2");
    for (pulse, spo2) in pulse_values.iter().zip(spo2_values.iter()) {
        println!("{},{},{}", cur_time.format("%Y-%m-%d %H:%M:%S"), pulse, spo2);
        cur_time += Duration::seconds(1);
    }
}

fn handle_set_device_id(oxdev: &HidDevice, mut queue: &mut CommandQueue, device_id: &str) {
    let mut device_id_bytes: Vec<u8> = device_id.bytes().collect();
    if device_id_bytes.len() > 7 {
        panic!("device ID cannot be longer than 7 bytes");
    }
    if device_id_bytes.iter().any(|b| *b > 0x7F) {
        panic!("device ID cannot contain bytes above 0x7F");
    }
    while device_id_bytes.len() < 7 {
        // right-pad with spaces
        device_id_bytes.push(0x20);
    }

    // set it!
    {
        let mut set_command = Vec::with_capacity(10);
        set_command.push(CommandCode::SetPropertyCommand.into());
        set_command.push(PropertyCode::DeviceId.into());
        set_command.extend_from_slice(&device_id_bytes);
        set_command.push(calculate_checksum(&set_command));
        send_to_oximeter(&oxdev, &set_command)
            .expect("failed to set device ID on oximeter");

        loop {
            receive_from_oximeter(&oxdev, &mut queue)
                .expect("failed to obtain set-device-ID response from oximeter");
            while let Some(response) = queue.dequeue_command() {
                if !is_checksum_ok(&response) {
                    continue;
                }
                if response.len() < 2 {
                    continue;
                }
                if response[0] != CommandCode::SetPropertyResponse.into() {
                    continue;
                }

                return;
            }
        }
    }
}


fn main() {
    env_logger::init();

    let opts = Opts::parse();

    let hidapi = HidApi::new()
        .expect("failed to instantiate HidApi");

    let oxdev = hidapi.open(opts.usb_vendor, opts.usb_product)
        .expect("failed to open oximeter device");

    // write init string
    send_to_oximeter(&oxdev, INIT_BYTESTRING)
        .expect("failed to send init string to oximeter");

    // read response
    let mut queue = CommandQueue::new();
    receive_from_oximeter(&oxdev, &mut queue)
        .expect("failed to obtain init response from oximeter");
    let init_expected = Some(vec![0xf0, 0x70]);
    let init_response = queue.dequeue_command();
    if init_response != init_expected {
        panic!("wrong init response: expected {:?}, obtained {:?}", init_expected, init_response);
    }

    match opts.subcommand {
        Subcommand::LiveData(live_data) => handle_live(&oxdev, &mut queue, !live_data.no_curve, live_data.debug),
        Subcommand::ListFiles => handle_list_files(&oxdev, &mut queue),
        Subcommand::ReadFile(read_file) => handle_read_file(&oxdev, &mut queue, read_file.file_index),
        Subcommand::SetDeviceId(u) => handle_set_device_id(&oxdev, &mut queue, &u.device_id),
    };
}


#[cfg(test)]
mod tests {
    use super::*;

    // the data in these tests is from the captures in contrib/poxymeter-protocol.txt

    const AUTO_HEADERS: [[u8; 21]; 3] = [
        *b"\xec\x00\x01\x01\x15\x09\x13\x0a\x0f\x38\x06\x00\x00\x00user\x00\x00\x35",
        *b"\xec\x00\x01\x02\x15\x09\x13\x0a\x10\x0b\x07\x00\x00\x00user\x00\x00\x0b",
        *b"\xec\x40\x01\x03\x15\x09\x13\x0a\x10\x1d\x0e\x00\x00\x00user\x00\x00\x65",
    ];

    const MANUAL_METADATA: [u8; 14] = [
        0xd0, 0x00, 0x15, 0x09, 0x12, 0x12, 0x2e, 0x08, 0x00, 0x00, 0x00, 0x01, 0x02, 0x4b,
    ];

    // SpO2 values of the third file, 14 seconds long
    const AUTO_SPO2: [u8; 30] = [
        0xed, 0x04, 0x01, 0x00, 0x00, 0x03, 0x7e, 0x7f, 0x75, 0x7f, 0x11, 0x11, 0x11, 0x11, 0x11, 0x10,
        0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x3e,
    ];

    #[test]
    fn auto_headers() {
        let lines: Vec<String> = AUTO_HEADERS.iter()
            .inspect(|h| assert!(is_checksum_ok(&h[..])))
            .map(|h| format_recording(&parse_auto_header(h).unwrap()))
            .collect();
        assert_eq!(lines, [
            "   1  2021-09-19 10:15:56  00:00:06",
            "   2  2021-09-19 10:16:11  00:00:07",
            "   3  2021-09-19 10:16:29  00:00:14",
        ]);
        assert_eq!(parse_auto_header(&AUTO_SPO2), None);
    }

    fn assert_survives_split(response: &[u8]) {
        for split in 1..response.len() {
            let mut queue = CommandQueue::new();
            queue.add_from_buffer(&response[..split]);
            assert_eq!(queue.dequeue_command(), None, "split at {}", split);

            let mut rest = response[split..].to_vec();
            rest.resize(64, 0x00);
            queue.add_from_buffer(&rest);
            assert_eq!(queue.dequeue_command(), Some(response.to_vec()), "split at {}", split);
            assert_eq!(queue.dequeue_command(), None, "split at {}", split);
        }
    }

    #[test]
    fn headers_in_two_reports() {
        for header in &AUTO_HEADERS {
            assert_survives_split(header);
        }
        assert_survives_split(&MANUAL_METADATA);
    }

    #[test]
    fn manual_metadata() {
        assert!(is_checksum_ok(&MANUAL_METADATA));
        let recording = parse_manual_metadata(&MANUAL_METADATA).unwrap().unwrap();
        assert_eq!(format_recording(&recording), "   1  2021-09-18 18:46:08  09:08:16");

        let mut empty = [0x00; 14];
        empty[0] = 0xd0;
        assert_eq!(parse_manual_metadata(&empty), Some(None));
    }

    #[test]
    fn auto_values_with_new_base_values() {
        let response = [
            0xed, 0x04, 0x02, 0x03, 0x00, 0x7f, 0x7f, 0x1e, 0x4c, 0x4c, 0x5d, 0x5d, 0x5d, 0x5d, 0x5d, 0x5d,
            0x5d, 0x5a, 0x05, 0x76, 0x71, 0x65, 0x0f, 0x76, 0x7f, 0x5b, 0x29, 0x76, 0x76, 0x54,
        ];
        assert!(is_checksum_ok(&response));
        let mut decoder = AutoDecoder::new(1000);
        decoder.base_value = 81; // from a previous response
        decoder.add_report(&response);
        assert_eq!(decoder.values, [
            69, 69, 69, 69, 68, 68, 68, 68, 68, 68, 68, 68, 68, 68, 68, 68, 68, 68, 68, 71, 73, 76,
            83, 92, 97, 98, 100, 101, 102, 104, 105, 104, 105,
        ]);
        assert!(!decoder.is_done());
    }

    #[test]
    fn auto_values_stop_at_the_length() {
        assert!(is_checksum_ok(&AUTO_SPO2));
        let expected = [94, 94, 94, 94, 94, 94, 94, 94, 94, 94, 94, 95, 255, 255];
        for length in [14, 13, 12, 11] {
            let mut decoder = AutoDecoder::new(length);
            decoder.add_report(&AUTO_SPO2);
            assert!(decoder.is_done());
            assert_eq!(decoder.values, expected[..length]);
        }
    }

    #[test]
    fn manual_values() {
        let response = [
            0xd3, 0x01, 0x00, 0x40, 0x10, 0x5e, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00,
            0x10, 0x00, 0x00, 0x22,
        ];
        assert!(is_checksum_ok(&response));
        let expected = [vec![94; 11], vec![93; 10], vec![92; 6]].concat();
        assert_eq!(decode_manual_report(&response), expected);
    }
}
