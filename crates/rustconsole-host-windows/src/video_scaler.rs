//! Scales a captured YUV picture to the encoded size with the GPU's video processor, in the same
//! copy that already moves each capture into the encoder's own texture.

use std::mem::ManuallyDrop;
use windows::Win32::Foundation::{RECT, TRUE};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext1, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_COLOR_SPACE_TYPE, DXGI_RATIONAL};
use windows::core::Interface;

pub struct VideoScaler {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext1,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input: Option<(usize, ID3D11VideoProcessorInputView)>,
    output: Option<(usize, ID3D11VideoProcessorOutputView)>,
}

impl VideoScaler {
    /// Both pictures use `color_space`: scaling keeps the picture's encoding.
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        input: (u32, u32),
        output: (u32, u32),
        frames_per_second: u32,
        color_space: DXGI_COLOR_SPACE_TYPE,
    ) -> windows::core::Result<Self> {
        let video_device: ID3D11VideoDevice = device.cast()?;
        let video_context: ID3D11VideoContext1 = context.cast()?;
        let rate = DXGI_RATIONAL {
            Numerator: frames_per_second,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: input.0,
            InputHeight: input.1,
            OutputFrameRate: rate,
            OutputWidth: output.0,
            OutputHeight: output.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: the description is fully initialized and the device supports video.
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content)? };
        // SAFETY: the enumerator belongs to this device.
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0)? };
        let whole = |(width, height): (u32, u32)| RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        // SAFETY: the processor belongs to this context and the rectangles are within both pictures.
        unsafe {
            video_context.VideoProcessorSetStreamSourceRect(
                &processor,
                0,
                true,
                Some(&whole(input)),
            );
            video_context.VideoProcessorSetStreamDestRect(
                &processor,
                0,
                true,
                Some(&whole(output)),
            );
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&whole(output)));
            video_context.VideoProcessorSetStreamColorSpace1(&processor, 0, color_space);
            video_context.VideoProcessorSetOutputColorSpace1(&processor, color_space);
        }
        Ok(Self {
            device: video_device,
            context: video_context,
            enumerator,
            processor,
            input: None,
            output: None,
        })
    }

    pub fn scale(
        &mut self,
        source: &ID3D11Texture2D,
        destination: &ID3D11Texture2D,
    ) -> windows::core::Result<()> {
        let source_key = source.as_raw() as usize;
        if self
            .input
            .as_ref()
            .is_none_or(|(key, _)| *key != source_key)
        {
            let description = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut view = None;
            // SAFETY: the texture and enumerator belong to this device.
            unsafe {
                self.device.CreateVideoProcessorInputView(
                    source,
                    &self.enumerator,
                    &description,
                    Some(&mut view),
                )?;
            }
            self.input = view.map(|view| (source_key, view));
        }
        let destination_key = destination.as_raw() as usize;
        if self
            .output
            .as_ref()
            .is_none_or(|(key, _)| *key != destination_key)
        {
            let description = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut view = None;
            // SAFETY: the texture and enumerator belong to this device.
            unsafe {
                self.device.CreateVideoProcessorOutputView(
                    destination,
                    &self.enumerator,
                    &description,
                    Some(&mut view),
                )?;
            }
            self.output = view.map(|view| (destination_key, view));
        }
        let (Some((_, input)), Some((_, output))) = (&self.input, &self.output) else {
            return Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_FAIL,
            ));
        };
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: TRUE,
            pInputSurface: ManuallyDrop::new(Some(input.clone())),
            ..Default::default()
        };
        let streams = [stream];
        // SAFETY: the views belong to this processor's device and stay alive during the call.
        let result = unsafe {
            self.context
                .VideoProcessorBlt(&self.processor, output, 0, &streams)
        };
        let [mut stream] = streams;
        // SAFETY: the stream owns one reference to the input view, released exactly once here.
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
        result
    }
}
