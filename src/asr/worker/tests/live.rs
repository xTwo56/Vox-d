use super::*;
use crate::{
    pipeline::{AudioPipeline, Delivery, canonical},
    segmentation::{CompletedSegment, Termination},
    vad::{Detector, Sensitivity},
};
use gst::prelude::*;
use std::{
    io::{self, Write},
    sync::mpsc::Sender,
};

struct Lines(Vec<u8>, Sender<String>);

impl Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.1
            .send(String::from_utf8(std::mem::take(&mut self.0)).unwrap())
            .map_err(io::Error::other)
    }
}

fn done(id: u64) -> CompletedSegment {
    CompletedSegment {
        segment: request(id).segment,
        reason: Termination::Silence,
    }
}

#[test]
fn synthetic_stream_delivers_during_silence_and_drains_shutdown_speech() {
    gst::init().unwrap();
    let worker =
        Worker::spawn(Capacity::default(), || Ok(|s: &Segment| Ok(transcript(s)))).unwrap();
    let (write, lines) = channel();
    let (log, logs) = channel();
    worker
        .listen(
            |live| {
                let source = gst_app::AppSrc::builder()
                    .format(gst::Format::Time)
                    .caps(&canonical())
                    .build();
                let mut stream = AudioPipeline::new(source.clone().upcast(), &canonical())?;
                stream.sink().set_leaky_type(gst_app::AppLeakyType::None);
                stream.start()?;
                let fixture = include_bytes!("../../../../tests/fixtures/jfk-speech.s16le");
                let pcm = [&fixture[..], &[0; 32000], &fixture[..]].concat();
                let mut buffer = gst::Buffer::from_mut_slice(pcm);
                buffer.get_mut().unwrap().set_pts(gst::ClockTime::ZERO);
                buffer
                    .get_mut()
                    .unwrap()
                    .set_duration(gst::ClockTime::from_seconds(7));
                source.push_buffer(buffer).unwrap();
                source.end_of_stream().unwrap();
                let mut vad = Detector::new(Sensitivity::default());
                let mut segments = Segmenter::default();
                let mut emitted = 0;
                loop {
                    live.check()?;
                    match stream.poll()? {
                        Delivery::Audio(chunk) => {
                            if let Some(completed) = segments.push(vad.classify(chunk)?) {
                                assert_eq!(completed.reason, Termination::Silence);
                                let start = completed.segment.start().as_millis();
                                let end = completed.segment.end().as_millis();
                                live.submit(completed)?;
                                // No subsequent submission or poll can trigger delivery.
                                let line = lines.recv().unwrap();
                                assert!(line.starts_with(&format!(
                                    "[id=1 start_ms={start} end_ms={end}] "
                                )));
                                emitted += 1;
                            }
                        }
                        Delivery::Pending => (),
                        Delivery::End => break,
                    }
                }
                assert_eq!(emitted, 1);
                live.submit(segments.end_capture(CaptureEnd::Shutdown).unwrap())?;
                stream.stop()
            },
            Lines(Vec::new(), write),
            |msg| log.send(msg.to_owned()).unwrap(),
        )
        .unwrap();
    let tail = lines.try_recv().unwrap();
    assert!(
        tail.starts_with("[id=2 ") && tail.contains("end_ms=7000]"),
        "{tail}"
    );
    assert!(lines.try_recv().is_err());
    let log = logs.try_iter().collect::<Vec<_>>().join("\n");
    assert!(log.contains("id=1 reason=Silence"));
    assert!(log.contains("id=2 reason=Shutdown"));
    assert!(log.contains("inference=13ms start_pts=Some"));
}

#[test]
fn reports_saturation_and_drains_accepted_work_after_capture_failure() {
    let (entered, running) = sync_channel(0);
    let (resume, wait) = sync_channel(0);
    let worker = Worker::spawn(
        Capacity {
            requests: 1,
            results: 1,
        },
        move || {
            Ok(move |s: &Segment| {
                if s.start().is_zero() {
                    entered.send(()).unwrap();
                    wait.recv().unwrap();
                }
                Ok(transcript(s))
            })
        },
    )
    .unwrap();
    let mut output = Vec::new();
    let (log, logs) = channel();
    let failure = worker
        .listen(
            |live| {
                live.submit(done(0))?;
                running.recv().unwrap();
                live.submit(done(1))?;
                live.submit(done(2))?;
                resume.send(()).unwrap();
                Err("microphone removed".into())
            },
            &mut output,
            |msg| log.send(msg.to_owned()).unwrap(),
        )
        .unwrap_err();
    assert!(failure.contains("microphone removed"));
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "[id=1 start_ms=0 end_ms=200] 0\n[id=2 start_ms=200 end_ms=400] 1\n"
    );
    assert!(
        logs.try_iter()
            .any(|msg| msg.starts_with("id=3 ") && msg.contains("rejected: ASR queue full"))
    );
}

#[test]
fn inference_error_is_reported_and_next_transcript_keeps_its_id() {
    let worker = Worker::spawn(Capacity::default(), || {
        Ok(|s: &Segment| {
            if s.start().is_zero() {
                Err("bad audio".into())
            } else {
                Ok(transcript(s))
            }
        })
    })
    .unwrap();
    let (log, logs) = channel();
    let mut output = Vec::new();
    worker
        .listen(
            |live| {
                live.submit(done(0))?;
                live.submit(done(1))
            },
            &mut output,
            |msg| log.send(msg.to_owned()).unwrap(),
        )
        .unwrap();
    assert!(
        logs.try_iter()
            .any(|msg| msg.contains("id=1 inference failed") && msg.contains("bad audio"))
    );
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "[id=2 start_ms=200 end_ms=400] 1\n"
    );
}

#[test]
fn worker_panic_reports_missing_accepted_requests() {
    let worker = Worker::spawn(Capacity::default(), || Ok(|_: &Segment| panic!("fatal"))).unwrap();
    let error = worker
        .listen(|live| live.submit(done(1)), io::sink(), |_| {})
        .unwrap_err();
    assert!(error.contains("Panicked") && error.contains("0 of 1 accepted"));
}

#[test]
fn output_failure_still_drains_accepted_work() {
    let (write, lines) = channel();
    drop(lines);
    let worker =
        Worker::spawn(Capacity::default(), || Ok(|s: &Segment| Ok(transcript(s)))).unwrap();
    let error = worker
        .listen(
            |live| {
                live.submit(done(1))?;
                live.submit(done(2))
            },
            Lines(Vec::new(), write),
            |_| {},
        )
        .unwrap_err();
    assert!(error.contains("transcript output"));
    assert!(!error.contains("of 2 accepted"));
}
