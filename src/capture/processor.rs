use crate::capture::types::{compute_ultrawide_16_9_crop, CropRect};
use serde::{Deserialize, Serialize};

/// Plano determinístico de recorte e redimensionamento na GPU (`BGRA -> NV12`).
///
/// Garante que o `RECT` de origem seja sempre recalculado e limitado (*clamped*) às dimensões reais
/// da `ID3D11Texture2D` recebida (evitando `E_INVALIDARG` durante redimensionamentos) e alinhado
/// a coordenadas pares exigidas pelo subsampling 4:2:0 do formato `NV12`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuConvertPlan {
    pub source_texture_width: u32,
    pub source_texture_height: u32,
    pub effective_content_width: u32,
    pub effective_content_height: u32,
    pub src_crop: CropRect,
    pub output_width: u32,
    pub output_height: u32,
}

/// Calcula o plano de conversão `BGRA -> NV12` na GPU para uma textura recebida pelo WGC.
///
/// - Limita `content_w` / `content_h` às dimensões físicas `texture_w` / `texture_h`.
/// - Quando `ultrawide_16_9_crop == true`, aplica `compute_ultrawide_16_9_crop` sobre a área válida.
/// - Garante `src_crop.x + src_crop.width <= texture_w` e `src_crop.y + src_crop.height <= texture_h`,
///   com coordenadas e dimensões pares (`>= 2`).
/// - Redimensiona preservando proporção caso o recorte exceda `max_output_w x max_output_h`
///   (quando ambos `> 0`), mantendo dimensões pares para `NV12`.
pub fn plan_gpu_bgra_to_nv12(
    texture_w: u32,
    texture_h: u32,
    content_w: u32,
    content_h: u32,
    ultrawide_16_9_crop: bool,
    max_output_w: u32,
    max_output_h: u32,
) -> Option<GpuConvertPlan> {
    let clamped_w = if content_w == 0 {
        texture_w
    } else {
        content_w.min(texture_w)
    };
    let clamped_h = if content_h == 0 {
        texture_h
    } else {
        content_h.min(texture_h)
    };

    let eff_w = clamped_w & !1;
    let eff_h = clamped_h & !1;
    if eff_w < 2 || eff_h < 2 {
        return None;
    }

    let raw_crop = if ultrawide_16_9_crop {
        compute_ultrawide_16_9_crop(eff_w, eff_h)
    } else {
        CropRect {
            x: 0,
            y: 0,
            width: eff_w,
            height: eff_h,
        }
    };

    // Garantia defensiva final de clamping contra as dimensões reais da textura GPU.
    let max_x = texture_w.saturating_sub(2) & !1;
    let max_y = texture_h.saturating_sub(2) & !1;
    let x = (raw_crop.x & !1).min(max_x);
    let y = (raw_crop.y & !1).min(max_y);
    let avail_w = texture_w.saturating_sub(x) & !1;
    let avail_h = texture_h.saturating_sub(y) & !1;
    let crop_w = (raw_crop.width & !1).min(avail_w);
    let crop_h = (raw_crop.height & !1).min(avail_h);

    if crop_w < 2 || crop_h < 2 {
        return None;
    }

    let src_crop = CropRect {
        x,
        y,
        width: crop_w,
        height: crop_h,
    };

    let (output_width, output_height) =
        compute_nv12_output_dimensions(src_crop.width, src_crop.height, max_output_w, max_output_h);
    if output_width < 2 || output_height < 2 {
        return None;
    }

    Some(GpuConvertPlan {
        source_texture_width: texture_w,
        source_texture_height: texture_h,
        effective_content_width: eff_w,
        effective_content_height: eff_h,
        src_crop,
        output_width,
        output_height,
    })
}

/// Calcula dimensões pares de saída NV12 preservando proporção sem ultrapassar `(max_w, max_h)`.
pub fn compute_nv12_output_dimensions(
    src_w: u32,
    src_h: u32,
    max_w: u32,
    max_h: u32,
) -> (u32, u32) {
    let sw = src_w & !1;
    let sh = src_h & !1;
    if sw < 2 || sh < 2 {
        return (0, 0);
    }

    let limit_w = if max_w >= 2 { max_w & !1 } else { sw };
    let limit_h = if max_h >= 2 { max_h & !1 } else { sh };

    if sw <= limit_w && sh <= limit_h {
        return (sw, sh);
    }

    // Compara sw/limit_w vs sh/limit_h sem ponto flutuante para escolher o eixo limitante.
    if u64::from(sw) * u64::from(limit_h) >= u64::from(sh) * u64::from(limit_w) {
        let out_w = limit_w;
        let out_h = (((u64::from(sh) * u64::from(limit_w)) / u64::from(sw)) as u32 & !1)
            .clamp(2, limit_h);
        (out_w, out_h)
    } else {
        let out_h = limit_h;
        let out_w = (((u64::from(sw) * u64::from(limit_h)) / u64::from(sh)) as u32 & !1)
            .clamp(2, limit_w);
        (out_w, out_h)
    }
}

#[cfg(windows)]
mod win_processor {
    use super::{plan_gpu_bgra_to_nv12, GpuConvertPlan};
    use crate::capture::health::{compute_sparse_sample_points, is_bgra_sample_all_zero};
    use std::mem::{align_of, size_of, ManuallyDrop};
    use windows::core::Interface;
    use windows::Win32::Foundation::{E_FAIL, RECT};
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext,
        ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
        ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
        D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
        D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
        D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
    };

    const SPARSE_SAMPLE_MAX_POINTS: u32 = 16;

    const _: () = {
        assert!(size_of::<D3D11_VIDEO_PROCESSOR_COLOR_SPACE>() == 4);
        assert!(align_of::<D3D11_VIDEO_PROCESSOR_COLOR_SPACE>() == 4);
    };

    /// Constrói `D3D11_VIDEO_PROCESSOR_COLOR_SPACE` respeitando o layout ABI de bitfields do `d3d11.h`.
    fn build_color_space(
        rgb_limited: bool,
        bt709: bool,
        nominal_range: u32,
    ) -> D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
        // bit 0: Usage (0 = playback)
        // bit 1: RGB_Range (0 = full 0..255, 1 = studio 16..235)
        // bit 2: YCbCr_Matrix (0 = BT.601, 1 = BT.709)
        // bit 3: YCbCr_xvYCC (0 = conventional)
        // bits 4..=5: Nominal_Range (0 = undefined, 1 = 16..235, 2 = 0..255)
        let bits: u32 = ((u32::from(rgb_limited) & 1) << 1)
            | ((u32::from(bt709) & 1) << 2)
            | ((nominal_range & 0b11) << 4);
        let mut cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default();
        unsafe {
            std::ptr::write(
                (&mut cs as *mut D3D11_VIDEO_PROCESSOR_COLOR_SPACE).cast::<u32>(),
                bits,
            );
        }
        cs
    }

    /// Guarda RAII para garantir liberação de `ManuallyDrop<Option<ID3D11VideoProcessorInputView>>`
    /// dentro de `D3D11_VIDEO_PROCESSOR_STREAM`, inclusive em caminhos de erro.
    struct StreamGuard {
        streams: [D3D11_VIDEO_PROCESSOR_STREAM; 1],
    }

    impl StreamGuard {
        fn new(input_view: ID3D11VideoProcessorInputView) -> Self {
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                pInputSurface: ManuallyDrop::new(Some(input_view)),
                ..Default::default()
            };
            Self { streams: [stream] }
        }

        fn as_slice(&self) -> &[D3D11_VIDEO_PROCESSOR_STREAM] {
            &self.streams
        }
    }

    impl Drop for StreamGuard {
        fn drop(&mut self) {
            unsafe {
                ManuallyDrop::drop(&mut self.streams[0].pInputSurface);
            }
        }
    }

    /// Resultado de uma conversão `BGRA -> NV12` executada diretamente na GPU.
    #[derive(Clone)]
    pub struct ConvertedNv12Frame {
        pub nv12_texture: ID3D11Texture2D,
        pub plan: GpuConvertPlan,
    }

    struct CachedProcessorState {
        input_width: u32,
        input_height: u32,
        output_width: u32,
        output_height: u32,
        enumerator: ID3D11VideoProcessorEnumerator,
        processor: ID3D11VideoProcessor,
    }

    /// Pipeline de conversão `BGRA -> NV12` e recorte ultrawide `16:9` via D3D11 Video Processor
    /// em memória de vídeo (zero cópia para RAM em regime contínuo).
    pub struct D3D11VideoProcessorPipeline {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        video_device: ID3D11VideoDevice,
        video_context: ID3D11VideoContext,
        cached: Option<CachedProcessorState>,
        staging_sample_tex: Option<ID3D11Texture2D>,
        output_frame_counter: u32,
    }

    impl D3D11VideoProcessorPipeline {
        pub fn new(
            device: ID3D11Device,
            context: ID3D11DeviceContext,
        ) -> windows::core::Result<Self> {
            let video_device: ID3D11VideoDevice = device.cast()?;
            let video_context: ID3D11VideoContext = context.cast()?;
            Ok(Self {
                device,
                context,
                video_device,
                video_context,
                cached: None,
                staging_sample_tex: None,
                output_frame_counter: 0,
            })
        }

        /// Recria enumerator/processor somente quando as dimensões da textura de entrada ou de saída
        /// mudam (ex.: redimensionamento da janela do jogo).
        fn ensure_processor(
            &mut self,
            input_width: u32,
            input_height: u32,
            output_width: u32,
            output_height: u32,
        ) -> windows::core::Result<&CachedProcessorState> {
            let needs_recreate = match &self.cached {
                Some(c) => {
                    c.input_width != input_width
                        || c.input_height != input_height
                        || c.output_width != output_width
                        || c.output_height != output_height
                }
                None => true,
            };

            if needs_recreate {
                let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: DXGI_RATIONAL {
                        Numerator: 60,
                        Denominator: 1,
                    },
                    InputWidth: input_width,
                    InputHeight: input_height,
                    OutputFrameRate: DXGI_RATIONAL {
                        Numerator: 60,
                        Denominator: 1,
                    },
                    OutputWidth: output_width,
                    OutputHeight: output_height,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                };

                let enumerator =
                    unsafe { self.video_device.CreateVideoProcessorEnumerator(&content_desc)? };
                let processor = unsafe { self.video_device.CreateVideoProcessor(&enumerator, 0)? };

                // Configura BT.709 (entrada RGB full-range -> saída NV12 studio range 16..235).
                let in_cs = build_color_space(false, true, 2);
                let out_cs = build_color_space(false, true, 1);
                unsafe {
                    self.video_context
                        .VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
                    self.video_context
                        .VideoProcessorSetOutputColorSpace(&processor, &out_cs);
                }

                self.cached = Some(CachedProcessorState {
                    input_width,
                    input_height,
                    output_width,
                    output_height,
                    enumerator,
                    processor,
                });
            }

            self.cached
                .as_ref()
                .ok_or_else(|| windows::core::Error::from(E_FAIL))
        }

        fn allocate_nv12_output_texture(
            &self,
            width: u32,
            height: u32,
        ) -> windows::core::Result<ID3D11Texture2D> {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut texture: Option<ID3D11Texture2D> = None;
            unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut texture))?;
            }
            texture.ok_or_else(|| windows::core::Error::from(E_FAIL))
        }

        /// Executa conversão `BGRA -> NV12` com recorte ultrawide `16:9` opcional diretamente na GPU.
        ///
        /// Recalcula e limita o `RECT` de origem dinamicamente às dimensões reais da `ID3D11Texture2D`
        /// recebida para evitar falhas de limites durante redimensionamento da janela.
        pub fn convert_bgra_to_nv12(
            &mut self,
            bgra_texture: &ID3D11Texture2D,
            content_w: u32,
            content_h: u32,
            ultrawide_16_9_crop: bool,
            max_output_w: u32,
            max_output_h: u32,
        ) -> windows::core::Result<Option<ConvertedNv12Frame>> {
            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe {
                bgra_texture.GetDesc(&mut src_desc);
            }

            let Some(plan) = plan_gpu_bgra_to_nv12(
                src_desc.Width,
                src_desc.Height,
                content_w,
                content_h,
                ultrawide_16_9_crop,
                max_output_w,
                max_output_h,
            ) else {
                return Ok(None);
            };

            let nv12_texture =
                self.allocate_nv12_output_texture(plan.output_width, plan.output_height)?;
            let nv12_resource: ID3D11Resource = nv12_texture.cast()?;
            let bgra_resource: ID3D11Resource = bgra_texture.cast()?;

            let output_frame_index = self.output_frame_counter;
            self.output_frame_counter = self.output_frame_counter.wrapping_add(1);

            let (enumerator, processor) = {
                let state = self.ensure_processor(
                    src_desc.Width,
                    src_desc.Height,
                    plan.output_width,
                    plan.output_height,
                )?;
                (state.enumerator.clone(), state.processor.clone())
            };

            let input_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
            unsafe {
                self.video_device.CreateVideoProcessorInputView(
                    &bgra_resource,
                    &enumerator,
                    &input_view_desc,
                    Some(&mut input_view),
                )?;
            }
            let input_view = input_view.ok_or_else(|| windows::core::Error::from(E_FAIL))?;

            let output_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
            unsafe {
                self.video_device.CreateVideoProcessorOutputView(
                    &nv12_resource,
                    &enumerator,
                    &output_view_desc,
                    Some(&mut output_view),
                )?;
            }
            let output_view = output_view.ok_or_else(|| windows::core::Error::from(E_FAIL))?;

            let src_rect = RECT {
                left: plan.src_crop.x as i32,
                top: plan.src_crop.y as i32,
                right: (plan.src_crop.x + plan.src_crop.width) as i32,
                bottom: (plan.src_crop.y + plan.src_crop.height) as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: plan.output_width as i32,
                bottom: plan.output_height as i32,
            };

            let stream_guard = StreamGuard::new(input_view);

            unsafe {
                self.video_context.VideoProcessorSetStreamSourceRect(
                    &processor,
                    0,
                    true,
                    Some(&src_rect as *const RECT),
                );
                self.video_context.VideoProcessorSetStreamDestRect(
                    &processor,
                    0,
                    true,
                    Some(&dst_rect as *const RECT),
                );
                self.video_context.VideoProcessorSetOutputTargetRect(
                    &processor,
                    true,
                    Some(&dst_rect as *const RECT),
                );
                self.video_context.VideoProcessorBlt(
                    &processor,
                    &output_view,
                    output_frame_index,
                    stream_guard.as_slice(),
                )?;
            }

            Ok(Some(ConvertedNv12Frame { nv12_texture, plan }))
        }

        /// Amostragem esparsa (até 16 pixels distribuídos em grade 4x4) usada SOMENTE nos
        /// quadros iniciais para detectar bloqueio silencioso (quadros 100% zerados).
        pub fn sample_bgra_texture_is_all_zero(
            &mut self,
            bgra_texture: &ID3D11Texture2D,
            content_w: u32,
            content_h: u32,
        ) -> windows::core::Result<bool> {
            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe {
                bgra_texture.GetDesc(&mut src_desc);
            }

            let eff_w = if content_w == 0 {
                src_desc.Width
            } else {
                content_w.min(src_desc.Width)
            };
            let eff_h = if content_h == 0 {
                src_desc.Height
            } else {
                content_h.min(src_desc.Height)
            };

            let points =
                compute_sparse_sample_points(eff_w, eff_h, SPARSE_SAMPLE_MAX_POINTS as usize);
            if points.is_empty() {
                return Ok(true);
            }

            if self.staging_sample_tex.is_none() {
                let staging_desc = D3D11_TEXTURE2D_DESC {
                    Width: SPARSE_SAMPLE_MAX_POINTS,
                    Height: 1,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging: Option<ID3D11Texture2D> = None;
                unsafe {
                    self.device
                        .CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
                }
                self.staging_sample_tex = staging;
            }

            let staging_tex = self
                .staging_sample_tex
                .as_ref()
                .ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            let staging_res: ID3D11Resource = staging_tex.cast()?;
            let src_res: ID3D11Resource = bgra_texture.cast()?;

            for (idx, &(x, y)) in points.iter().enumerate() {
                let src_box = D3D11_BOX {
                    left: x,
                    top: y,
                    front: 0,
                    right: x + 1,
                    bottom: y + 1,
                    back: 1,
                };
                unsafe {
                    self.context.CopySubresourceRegion(
                        &staging_res,
                        0,
                        idx as u32,
                        0,
                        0,
                        &src_res,
                        0,
                        Some(&src_box as *const D3D11_BOX),
                    );
                }
            }

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                self.context
                    .Map(&staging_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            }

            let sample_byte_len = points.len() * 4;
            let all_zero = if mapped.pData.is_null() {
                true
            } else {
                let slice = unsafe {
                    std::slice::from_raw_parts(mapped.pData as *const u8, sample_byte_len)
                };
                is_bgra_sample_all_zero(slice)
            };

            unsafe {
                self.context.Unmap(&staging_res, 0);
            }

            Ok(all_zero)
        }
    }
}

#[cfg(windows)]
pub use win_processor::{ConvertedNv12Frame, D3D11VideoProcessorPipeline};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_clamps_crop_and_preserves_even_nv12_alignment() {
        // Textura menor que content_size (transição de redimensionamento): deve limitar à textura real.
        let plan = plan_gpu_bgra_to_nv12(1280, 720, 3440, 1440, true, 1920, 1080)
            .expect("plano válido após clamping");
        assert_eq!(plan.src_crop.x, 0);
        assert_eq!(plan.src_crop.y, 0);
        assert_eq!(plan.src_crop.width, 1280);
        assert_eq!(plan.src_crop.height, 720);
        assert_eq!(plan.output_width, 1280);
        assert_eq!(plan.output_height, 720);

        // Ultrawide 3440x1440 -> recorte 16:9 centralizado (2560x1440) -> downscale 1920x1080.
        let uw = plan_gpu_bgra_to_nv12(3440, 1440, 3440, 1440, true, 1920, 1080)
            .expect("plano ultrawide válido");
        assert_eq!(
            uw.src_crop,
            CropRect {
                x: 440,
                y: 0,
                width: 2560,
                height: 1440,
            }
        );
        assert_eq!(uw.output_width, 1920);
        assert_eq!(uw.output_height, 1080);

        // Dimensões inválidas (< 2 px) retornam None com segurança.
        assert!(plan_gpu_bgra_to_nv12(1, 1080, 1, 1080, true, 1920, 1080).is_none());
        assert!(plan_gpu_bgra_to_nv12(1920, 0, 1920, 0, true, 1920, 1080).is_none());
    }
}
