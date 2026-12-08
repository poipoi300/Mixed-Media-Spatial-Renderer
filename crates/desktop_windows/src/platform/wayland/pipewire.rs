use std::cell::RefCell;
use std::io::Cursor;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use pipewire::loop_::Timeout;
use pipewire::main_loop::MainLoopRc;
use pipewire::properties::properties;
use pipewire::spa::buffer::{ChunkFlags, Data, DataType};
use pipewire::spa::param::{
    format::{FormatProperties, MediaSubtype, MediaType},
    video::{VideoFormat, VideoInfoRaw},
    ParamType,
};
use pipewire::spa::pod::{self, Pod};
use pipewire::spa::utils::{Direction, Fraction, Rectangle, SpaTypes};
use pipewire::stream::{StreamFlags, StreamListener, StreamRc, StreamState};

use super::platform_error;
use crate::capture::FrameMailbox;
use crate::Error;

pub(super) struct VideoStream {
    // Unregister callbacks before dropping the stream.
    _listener: StreamListener<Receiver>,
    stream: StreamRc,
    main_loop: MainLoopRc,
    status: Rc<RefCell<StreamStatus>>,
}

#[derive(Default)]
struct StreamStatus {
    error: Option<Error>,
    received_frame: bool,
}

struct Receiver {
    format: Option<VideoInfoRaw>,
    mailbox: Arc<FrameMailbox>,
    status: Rc<RefCell<StreamStatus>>,
}

impl VideoStream {
    pub(super) fn connect(node: u32, mailbox: Arc<FrameMailbox>) -> Result<Self, Error> {
        pipewire::init();
        let main_loop = MainLoopRc::new(None).map_err(pipewire_error)?;
        let context =
            pipewire::context::ContextRc::new(&main_loop, None).map_err(pipewire_error)?;
        let core = context.connect_rc(None).map_err(pipewire_error)?;
        let stream = StreamRc::new(
            core,
            "Live window capture",
            properties! {
                *pipewire::keys::MEDIA_TYPE => "Video",
                *pipewire::keys::MEDIA_CATEGORY => "Capture",
                *pipewire::keys::MEDIA_ROLE => "Screen",
            },
        )
        .map_err(pipewire_error)?;

        let status = Rc::new(RefCell::new(StreamStatus::default()));
        let listener = stream
            .add_local_listener_with_user_data(Receiver {
                format: None,
                mailbox,
                status: Rc::clone(&status),
            })
            .param_changed(|_, receiver, id, param| {
                if id == ParamType::Format.as_raw() {
                    receiver.format = param.and_then(|param| match video_info(param) {
                        Ok(format) => Some(format),
                        Err(error) => {
                            receiver.status.borrow_mut().error = Some(error);
                            None
                        }
                    });
                }
            })
            .process(|stream, receiver| {
                if let Some(mut buffer) = stream.dequeue_buffer() {
                    if let Err(error) = receiver.receive(buffer.datas_mut()) {
                        receiver.status.borrow_mut().error = Some(error);
                    }
                }
            })
            .register()
            .map_err(pipewire_error)?;
        let params = raw_video_params()?;
        let video = Pod::from_bytes(&params)
            .ok_or_else(|| Error::Platform("invalid PipeWire video parameters".into()))?;
        stream
            .connect(
                Direction::Input,
                Some(node),
                StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::DONT_RECONNECT,
                &mut [video],
            )
            .map_err(pipewire_error)?;
        Ok(Self {
            _listener: listener,
            stream,
            main_loop,
            status,
        })
    }

    /// An iteration is bounded so the capture thread can service shutdown,
    /// refresh requests and niri window status even when video is static.
    pub(super) fn iterate(&self) -> Result<bool, Error> {
        let result = self
            .main_loop
            .loop_()
            .iterate(Timeout::Finite(Duration::from_millis(40)));
        // PipeWire reports a negative errno for an interrupted loop poll.
        if result < 0 {
            let error = std::io::Error::from_raw_os_error(-result);
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(pipewire_error(error));
            }
        }
        let mut status = self.status.borrow_mut();
        if let Some(error) = status.error.take() {
            return Err(error);
        }
        match self.stream.state() {
            StreamState::Error(message) => Err(pipewire_error(message)),
            StreamState::Unconnected => Err(pipewire_error("the video stream disconnected")),
            _ => Ok(status.received_frame),
        }
    }
}

impl Receiver {
    fn receive(&self, planes: &mut [Data]) -> Result<(), Error> {
        let (Some(format), [plane]) = (self.format, planes) else {
            return Ok(());
        };
        if plane.as_raw().chunk.is_null() {
            return Err(invalid_frame());
        }
        let chunk = plane.chunk();
        if chunk.size() == 0 || chunk.flags().contains(ChunkFlags::CORRUPTED) {
            return Ok(());
        }
        if !matches!(plane.type_(), DataType::MemFd | DataType::MemPtr) {
            return Err(Error::UnsupportedFeature(
                "PipeWire must provide CPU-readable video buffers",
            ));
        }
        self.status.borrow_mut().received_frame = true;
        let offset = chunk.offset() as usize;
        let length = chunk.size() as usize;
        let stride = usize::try_from(chunk.stride()).map_err(|_| invalid_frame())?;
        let size = format.size();
        deliver_if_admitted(&self.mailbox, size, || {
            let bytes = plane
                .data()
                .and_then(|data| data.get(offset..offset.checked_add(length)?))
                .ok_or_else(invalid_frame)?;
            packed_rgba(bytes, size, stride, format.format())
        })
    }
}

fn deliver_if_admitted(
    mailbox: &FrameMailbox,
    size: Rectangle,
    copy: impl FnOnce() -> Result<Vec<u8>, Error>,
) -> Result<(), Error> {
    if mailbox.admit_frame() {
        mailbox.deliver(size.width, size.height, copy()?);
    }
    Ok(())
}

fn packed_rgba(
    data: &[u8],
    size: Rectangle,
    stride: usize,
    format: VideoFormat,
) -> Result<Vec<u8>, Error> {
    let row_bytes = (size.width as usize)
        .checked_mul(4)
        .ok_or_else(invalid_frame)?;
    let height = size.height as usize;
    let length = row_bytes.checked_mul(height).ok_or_else(invalid_frame)?;
    if row_bytes == 0 || height == 0 || stride < row_bytes {
        return Err(invalid_frame());
    }
    // Padding after the final row need not be present in the chunk.
    let needed = (height - 1)
        .checked_mul(stride)
        .and_then(|last_row| last_row.checked_add(row_bytes))
        .ok_or_else(invalid_frame)?;
    let data = data.get(..needed).ok_or_else(invalid_frame)?;
    let swap = matches!(format, VideoFormat::BGRA | VideoFormat::BGRx);
    let opaque = matches!(format, VideoFormat::BGRx | VideoFormat::RGBx);
    let mut pixels = Vec::with_capacity(length);
    for row in data.chunks(stride) {
        if swap || opaque {
            for pixel in row[..row_bytes].as_chunks::<4>().0 {
                let [red, blue] = if swap {
                    [pixel[2], pixel[0]]
                } else {
                    [pixel[0], pixel[2]]
                };
                let alpha = if opaque { 255 } else { pixel[3] };
                pixels.extend_from_slice(&[red, pixel[1], blue, alpha]);
            }
        } else {
            pixels.extend_from_slice(&row[..row_bytes]);
        }
    }
    Ok(pixels)
}

fn video_info(param: &Pod) -> Result<VideoInfoRaw, Error> {
    let mut info = VideoInfoRaw::new();
    info.parse(param).map_err(pipewire_error)?;
    if !matches!(
        info.format(),
        VideoFormat::BGRA | VideoFormat::BGRx | VideoFormat::RGBA | VideoFormat::RGBx
    ) {
        return Err(Error::UnsupportedFeature(
            "PipeWire video format is not packed 32-bit RGB",
        ));
    }
    Ok(info)
}

fn raw_video_params() -> Result<Vec<u8>, Error> {
    // No modifier property: negotiate shared memory with the producer.
    // DMA-BUF formats may be tiled and require GPU import.
    let object = pod::object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRA,
            VideoFormat::BGRA,
            VideoFormat::BGRx,
            VideoFormat::RGBA,
            VideoFormat::RGBx,
        ),
        pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: 640,
                height: 480
            },
            Rectangle {
                width: 1,
                height: 1
            },
            Rectangle {
                width: 16384,
                height: 16384
            }
        ),
        pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 60, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction {
                num: 1000,
                denom: 1
            }
        ),
    );
    pod::serialize::PodSerializer::serialize(Cursor::new(Vec::new()), &pod::Value::Object(object))
        .map(|(bytes, _)| bytes.into_inner())
        .map_err(pipewire_error)
}

fn invalid_frame() -> Error {
    Error::Platform("PipeWire returned an invalid video frame layout".into())
}

fn pipewire_error(error: impl std::fmt::Display) -> Error {
    platform_error("capturing PipeWire video", error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FramePacing;

    #[test]
    fn converts_bgra_and_strips_row_padding() {
        let size = Rectangle {
            width: 1,
            height: 2,
        };
        let source = [3, 2, 1, 4, 90, 91, 7, 6, 5, 8];
        assert_eq!(
            packed_rgba(&source, size, 6, VideoFormat::BGRA).unwrap(),
            [1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert_eq!(
            packed_rgba(&source, size, 6, VideoFormat::BGRx).unwrap(),
            [1, 2, 3, 255, 5, 6, 7, 255]
        );
        assert!(packed_rgba(&source[..9], size, 6, VideoFormat::BGRA).is_err());
        assert!(packed_rgba(&source, size, 3, VideoFormat::BGRA).is_err());
    }

    #[test]
    fn rgba_is_kept_and_rgbx_becomes_opaque() {
        let size = Rectangle {
            width: 1,
            height: 1,
        };
        let source = [101, 102, 103, 25];
        assert_eq!(
            packed_rgba(&source, size, 4, VideoFormat::RGBA).unwrap(),
            source
        );
        assert_eq!(
            packed_rgba(&source, size, 4, VideoFormat::RGBx).unwrap(),
            [101, 102, 103, 255]
        );
    }

    #[test]
    fn dropped_frames_never_copy_pixels() {
        let size = Rectangle {
            width: 1,
            height: 1,
        };
        let paused = FrameMailbox::new(FramePacing::Paused);
        deliver_if_admitted(&paused, size, || panic!("copied a paused frame")).unwrap();

        let throttled = FrameMailbox::new(FramePacing::Throttled {
            minimum_interval: Duration::from_secs(60),
        });
        deliver_if_admitted(&throttled, size, || Ok(vec![1, 2, 3, 4])).unwrap();
        deliver_if_admitted(&throttled, size, || panic!("copied a throttled frame")).unwrap();
    }
}
