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

/// Largura fixa das miniaturas 320×180 da linha do tempo (seção 10).
pub const THUMBNAIL_WIDTH: u32 = 320;
/// Altura fixa das miniaturas 320×180 da linha do tempo (seção 10).
pub const THUMBNAIL_HEIGHT: u32 = 180;
/// Número máximo de slots STAGING de 320×180 na GPU (seções 2.1 e 10).
pub const THUMBNAIL_STAGING_SLOT_COUNT: usize = 2;

/// Plano determinístico de redução na GPU para miniatura BGRA 320×180 com preservação de proporção.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbnailDownscalePlan {
    pub source_texture_width: u32,
    pub source_texture_height: u32,
    pub src_crop: CropRect,
    pub dst_rect: CropRect,
    pub output_width: u32,
    pub output_height: u32,
}

/// Calcula o plano de redução na GPU de uma textura BGRA qualquer para `320×180`,
/// preservando a proporção dentro do quadro de saída (letterbox/pillarbox) e limitando
/// o retângulo de origem às dimensões físicas da textura.
pub fn plan_gpu_thumbnail_320x180(
    texture_w: u32,
    texture_h: u32,
    content_w: u32,
    content_h: u32,
    ultrawide_16_9_crop: bool,
) -> Option<ThumbnailDownscalePlan> {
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
    if clamped_w < 2 || clamped_h < 2 {
        return None;
    }

    let raw_crop = if ultrawide_16_9_crop {
        compute_ultrawide_16_9_crop(clamped_w, clamped_h)
    } else {
        CropRect {
            x: 0,
            y: 0,
            width: clamped_w,
            height: clamped_h,
        }
    };

    let x = raw_crop.x.min(texture_w.saturating_sub(2));
    let y = raw_crop.y.min(texture_h.saturating_sub(2));
    let crop_w = raw_crop.width.min(texture_w.saturating_sub(x));
    let crop_h = raw_crop.height.min(texture_h.saturating_sub(y));
    if crop_w < 2 || crop_h < 2 {
        return None;
    }

    let src_crop = CropRect {
        x,
        y,
        width: crop_w,
        height: crop_h,
    };

    // Ajusta proporcionalmente em 320×180 sem distorção.
    let (dst_w, dst_h) = if u64::from(crop_w) * u64::from(THUMBNAIL_HEIGHT)
        >= u64::from(crop_h) * u64::from(THUMBNAIL_WIDTH)
    {
        let w = THUMBNAIL_WIDTH;
        let h = (((u64::from(crop_h) * u64::from(THUMBNAIL_WIDTH)) / u64::from(crop_w)) as u32)
            .clamp(2, THUMBNAIL_HEIGHT);
        (w, h)
    } else {
        let h = THUMBNAIL_HEIGHT;
        let w = (((u64::from(crop_w) * u64::from(THUMBNAIL_HEIGHT)) / u64::from(crop_h)) as u32)
            .clamp(2, THUMBNAIL_WIDTH);
        (w, h)
    };

    let dst_x = (THUMBNAIL_WIDTH.saturating_sub(dst_w)) / 2;
    let dst_y = (THUMBNAIL_HEIGHT.saturating_sub(dst_h)) / 2;

    Some(ThumbnailDownscalePlan {
        source_texture_width: texture_w,
        source_texture_height: texture_h,
        src_crop,
        dst_rect: CropRect {
            x: dst_x,
            y: dst_y,
            width: dst_w,
            height: dst_h,
        },
        output_width: THUMBNAIL_WIDTH,
        output_height: THUMBNAIL_HEIGHT,
    })
}

/// Copia linhas BGRA de uma textura STAGING mapeada respeitando `row_pitch` (`D3D11_MAPPED_SUBRESOURCE::RowPitch`),
/// produzindo um buffer contíguo de `width * height * 4` bytes antes do `Unmap`.
pub fn copy_bgra_rows_with_pitch(
    src: &[u8],
    row_pitch: usize,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, String> {
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| "overflow no cálculo de row_bytes BGRA".to_string())?;
    let h = height as usize;
    if width == 0 || height == 0 {
        return Err("dimensões BGRA inválidas (0)".to_string());
    }
    if row_pitch < row_bytes {
        return Err(format!(
            "row_pitch ({row_pitch}) menor que row_bytes ({row_bytes})"
        ));
    }
    let required_src = if h == 1 {
        row_bytes
    } else {
        row_pitch
            .checked_mul(h - 1)
            .and_then(|v| v.checked_add(row_bytes))
            .ok_or_else(|| "overflow no cálculo de tamanho da fonte mapeada".to_string())?
    };
    if src.len() < required_src {
        return Err(format!(
            "buffer mapeado menor que o necessário ({} < {required_src})",
            src.len()
        ));
    }

    let mut packed = vec![0u8; row_bytes * h];
    for row in 0..h {
        let src_offset = row * row_pitch;
        let dst_offset = row * row_bytes;
        packed[dst_offset..dst_offset + row_bytes]
            .copy_from_slice(&src[src_offset..src_offset + row_bytes]);
    }
    Ok(packed)
}

/// Metadados associados a um slot STAGING em voo na GPU para miniatura 320×180.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThumbnailSlotMeta {
    pub session_id: i64,
    pub segment_id: Option<i64>,
    pub seq: u32,
    pub generation: u64,
    pub timestamp_ms: u64,
}

/// Resultado de tentativa não-bloqueante de iniciar redução 320×180 em um dos 2 slots STAGING.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbnailGpuSubmitOutcome {
    Submitted { slot_index: usize },
    SkippedBothSlotsBusy,
    SkippedInvalidFrame,
}

/// Resultado de tentativa não-bloqueante (`D3D11_MAP_FLAG_DO_NOT_WAIT`) de ler um slot STAGING.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThumbnailGpuPollOutcome {
    Idle,
    StillDrawing { slot_index: usize },
    Ready {
        slot_index: usize,
        meta: ThumbnailSlotMeta,
        width: u32,
        height: u32,
        bgra_bytes: Vec<u8>,
    },
}

#[cfg(windows)]
mod win_processor {
    use super::{
        copy_bgra_rows_with_pitch, plan_gpu_bgra_to_nv12, plan_gpu_thumbnail_320x180,
        GpuConvertPlan, ThumbnailGpuPollOutcome, ThumbnailGpuSubmitOutcome, ThumbnailSlotMeta,
        THUMBNAIL_HEIGHT, THUMBNAIL_STAGING_SLOT_COUNT, THUMBNAIL_WIDTH,
    };
    use crate::capture::health::{compute_sparse_sample_points, is_bgra_sample_all_zero};
    use std::mem::{align_of, size_of, ManuallyDrop};
    use windows::core::Interface;
    use windows::Win32::Foundation::{E_FAIL, RECT};
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext,
        ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
        ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
        D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_FLAG_DO_NOT_WAIT,
        D3D11_MAP_READ, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
        D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;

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

    // Algumas GPUs recusam uma entrada BGRA criada apenas com BIND_SHADER_RESOURCE.
    // Reutilize uma textura compatível só após essa recusa, sem readback para a CPU.
    struct InputCopy {
        texture: ID3D11Texture2D,
        width: u32,
        height: u32,
        bindings: u32,
    }

    fn bgra_input_view(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        video: &ID3D11VideoDevice,
        enumerator: &ID3D11VideoProcessorEnumerator,
        source: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
        cache: &mut Option<InputCopy>,
    ) -> windows::core::Result<ID3D11VideoProcessorInputView> {
        use windows::Win32::Foundation::E_INVALIDARG;
        let view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let create = |texture: &ID3D11Texture2D| {
            let mut view = None;
            unsafe {
                video.CreateVideoProcessorInputView(
                    texture,
                    enumerator,
                    &view_desc,
                    Some(&mut view),
                )?;
            }
            view.ok_or_else(|| windows::core::Error::from(E_FAIL))
        };
        if cache.as_ref().is_some_and(|c| {
            c.width != desc.Width || c.height != desc.Height || c.bindings != desc.BindFlags
        }) {
            *cache = None;
        }
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            || desc.SampleDesc.Count != 1
            || desc.MipLevels != 1
            || desc.ArraySize != 1
            || desc.BindFlags & D3D11_BIND_RENDER_TARGET.0 as u32 != 0
        {
            return create(source);
        }
        let copy = if let Some(existing) = cache {
            existing
        } else {
            match create(source) {
                Err(e) if e.code() == E_INVALIDARG => {}
                result => return result,
            }
            let compatible = D3D11_TEXTURE2D_DESC {
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                Usage: D3D11_USAGE_DEFAULT,
                CPUAccessFlags: 0,
                MiscFlags: 0,
                ..*desc
            };
            let mut texture = None;
            unsafe {
                device.CreateTexture2D(&compatible, None, Some(&mut texture))?;
            }
            cache.insert(InputCopy {
                texture: texture.ok_or_else(|| windows::core::Error::from(E_FAIL))?,
                width: desc.Width,
                height: desc.Height,
                bindings: desc.BindFlags,
            })
        };
        let view = create(&copy.texture)?;
        unsafe {
            context.CopyResource(&copy.texture, source);
        }
        Ok(view)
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
        input_copy: Option<InputCopy>,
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
                input_copy: None,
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

            let input_view = bgra_input_view(
                &self.device,
                &self.context,
                &self.video_device,
                &enumerator,
                bgra_texture,
                &src_desc,
                &mut self.input_copy,
            )?;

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

    struct StagingThumbSlot {
        texture: ID3D11Texture2D,
        in_flight: Option<ThumbnailSlotMeta>,
    }

    /// Redimensionador D3D11 dedicado para miniaturas 320×180 com 2 slots STAGING não-bloqueantes
    /// (seções 2.1 e 10):
    /// - Deve permanecer exclusivamente na thread dona do `ID3D11DeviceContext` imediato.
    /// - Executa `VideoProcessorBlt` para RT BGRA 320×180 e `CopyResource` para um dos 2 slots STAGING.
    /// - Lê em tick posterior com `Map(D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT)`: em
    ///   `DXGI_ERROR_WAS_STILL_DRAWING`, adia sem flush nem espera ativa; se ambos ocupados, pula amostra.
    /// - Respeita `RowPitch` e chama `Unmap` antes de entregar os bytes ao worker JPEG/WIC.
    pub struct D3D11ThumbnailScaler {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        video_device: ID3D11VideoDevice,
        video_context: ID3D11VideoContext,
        cached: Option<CachedProcessorState>,
        input_copy: Option<InputCopy>,
        rt_bgra_320x180: ID3D11Texture2D,
        staging_slots: [StagingThumbSlot; THUMBNAIL_STAGING_SLOT_COUNT],
        next_submit_slot: usize,
        frame_counter: u32,
        skipped_busy_count: u64,
    }

    impl D3D11ThumbnailScaler {
        pub fn new(
            device: ID3D11Device,
            context: ID3D11DeviceContext,
        ) -> windows::core::Result<Self> {
            let video_device: ID3D11VideoDevice = device.cast()?;
            let video_context: ID3D11VideoContext = context.cast()?;

            let rt_desc = D3D11_TEXTURE2D_DESC {
                Width: THUMBNAIL_WIDTH,
                Height: THUMBNAIL_HEIGHT,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut rt_opt: Option<ID3D11Texture2D> = None;
            unsafe {
                device.CreateTexture2D(&rt_desc, None, Some(&mut rt_opt))?;
            }
            let rt_bgra_320x180 = rt_opt.ok_or_else(|| windows::core::Error::from(E_FAIL))?;

            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: THUMBNAIL_WIDTH,
                Height: THUMBNAIL_HEIGHT,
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

            let mut slot0_opt: Option<ID3D11Texture2D> = None;
            let mut slot1_opt: Option<ID3D11Texture2D> = None;
            unsafe {
                device.CreateTexture2D(&staging_desc, None, Some(&mut slot0_opt))?;
                device.CreateTexture2D(&staging_desc, None, Some(&mut slot1_opt))?;
            }
            let slot0 = slot0_opt.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            let slot1 = slot1_opt.ok_or_else(|| windows::core::Error::from(E_FAIL))?;

            Ok(Self {
                device,
                context,
                video_device,
                video_context,
                cached: None,
                input_copy: None,
                rt_bgra_320x180,
                staging_slots: [
                    StagingThumbSlot {
                        texture: slot0,
                        in_flight: None,
                    },
                    StagingThumbSlot {
                        texture: slot1,
                        in_flight: None,
                    },
                ],
                next_submit_slot: 0,
                frame_counter: 0,
                skipped_busy_count: 0,
            })
        }

        pub fn skipped_busy_count(&self) -> u64 {
            self.skipped_busy_count
        }

        pub fn occupied_slot_count(&self) -> usize {
            self.staging_slots
                .iter()
                .filter(|s| s.in_flight.is_some())
                .count()
        }

        /// Invalida slots pendentes de gerações anteriores (ex.: após perda de foco / pausa).
        pub fn invalidate_generation(&mut self, current_generation: u64) {
            for slot in &mut self.staging_slots {
                if let Some(meta) = slot.in_flight {
                    if meta.generation != current_generation {
                        slot.in_flight = None;
                    }
                }
            }
        }

        fn ensure_processor(
            &mut self,
            input_width: u32,
            input_height: u32,
        ) -> windows::core::Result<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)> {
            let needs_recreate = match &self.cached {
                Some(c) => {
                    c.input_width != input_width
                        || c.input_height != input_height
                        || c.output_width != THUMBNAIL_WIDTH
                        || c.output_height != THUMBNAIL_HEIGHT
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
                    OutputWidth: THUMBNAIL_WIDTH,
                    OutputHeight: THUMBNAIL_HEIGHT,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                };
                let enumerator =
                    unsafe { self.video_device.CreateVideoProcessorEnumerator(&content_desc)? };
                let processor = unsafe { self.video_device.CreateVideoProcessor(&enumerator, 0)? };

                let rgb_full = build_color_space(false, true, 2);
                unsafe {
                    self.video_context
                        .VideoProcessorSetStreamColorSpace(&processor, 0, &rgb_full);
                    self.video_context
                        .VideoProcessorSetOutputColorSpace(&processor, &rgb_full);
                }

                self.cached = Some(CachedProcessorState {
                    input_width,
                    input_height,
                    output_width: THUMBNAIL_WIDTH,
                    output_height: THUMBNAIL_HEIGHT,
                    enumerator,
                    processor,
                });
            }

            let state = self
                .cached
                .as_ref()
                .ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            Ok((state.enumerator.clone(), state.processor.clone()))
        }

        /// Reduz `bgra_texture` para 320×180 na GPU e dispara `CopyResource` para um slot STAGING livre.
        /// Se ambos os slots estiverem ocupados, pula imediatamente sem bloquear a captura.
        pub fn submit_downscale_to_staging(
            &mut self,
            bgra_texture: &ID3D11Texture2D,
            content_w: u32,
            content_h: u32,
            ultrawide_16_9_crop: bool,
            meta: ThumbnailSlotMeta,
        ) -> windows::core::Result<ThumbnailGpuSubmitOutcome> {
            let free_slot = (0..THUMBNAIL_STAGING_SLOT_COUNT)
                .map(|offset| (self.next_submit_slot + offset) % THUMBNAIL_STAGING_SLOT_COUNT)
                .find(|&idx| self.staging_slots[idx].in_flight.is_none());

            let Some(slot_index) = free_slot else {
                self.skipped_busy_count = self.skipped_busy_count.saturating_add(1);
                return Ok(ThumbnailGpuSubmitOutcome::SkippedBothSlotsBusy);
            };

            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe {
                bgra_texture.GetDesc(&mut src_desc);
            }
            let Some(plan) = plan_gpu_thumbnail_320x180(
                src_desc.Width,
                src_desc.Height,
                content_w,
                content_h,
                ultrawide_16_9_crop,
            ) else {
                return Ok(ThumbnailGpuSubmitOutcome::SkippedInvalidFrame);
            };

            let (enumerator, processor) = self.ensure_processor(src_desc.Width, src_desc.Height)?;
            let rt_res: ID3D11Resource = self.rt_bgra_320x180.cast()?;
            let staging_res: ID3D11Resource = self.staging_slots[slot_index].texture.cast()?;

            let input_view = bgra_input_view(
                &self.device,
                &self.context,
                &self.video_device,
                &enumerator,
                bgra_texture,
                &src_desc,
                &mut self.input_copy,
            )?;

            let output_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut output_view_opt: Option<ID3D11VideoProcessorOutputView> = None;
            unsafe {
                self.video_device.CreateVideoProcessorOutputView(
                    &rt_res,
                    &enumerator,
                    &output_view_desc,
                    Some(&mut output_view_opt),
                )?;
            }
            let output_view = output_view_opt.ok_or_else(|| windows::core::Error::from(E_FAIL))?;

            let src_rect = RECT {
                left: plan.src_crop.x as i32,
                top: plan.src_crop.y as i32,
                right: (plan.src_crop.x + plan.src_crop.width) as i32,
                bottom: (plan.src_crop.y + plan.src_crop.height) as i32,
            };
            let dst_rect = RECT {
                left: plan.dst_rect.x as i32,
                top: plan.dst_rect.y as i32,
                right: (plan.dst_rect.x + plan.dst_rect.width) as i32,
                bottom: (plan.dst_rect.y + plan.dst_rect.height) as i32,
            };
            let target_rect = RECT {
                left: 0,
                top: 0,
                right: THUMBNAIL_WIDTH as i32,
                bottom: THUMBNAIL_HEIGHT as i32,
            };

            let frame_idx = self.frame_counter;
            self.frame_counter = self.frame_counter.wrapping_add(1);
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
                    Some(&target_rect as *const RECT),
                );
                self.video_context.VideoProcessorBlt(
                    &processor,
                    &output_view,
                    frame_idx,
                    stream_guard.as_slice(),
                )?;
                self.context.CopyResource(&staging_res, &rt_res);
            }

            self.staging_slots[slot_index].in_flight = Some(meta);
            self.next_submit_slot = (slot_index + 1) % THUMBNAIL_STAGING_SLOT_COUNT;
            Ok(ThumbnailGpuSubmitOutcome::Submitted { slot_index })
        }

        /// Tenta ler o slot STAGING mais antigo sem bloquear (`D3D11_MAP_FLAG_DO_NOT_WAIT`).
        /// Em `DXGI_ERROR_WAS_STILL_DRAWING`, adia mantendo o slot sem executar `Flush`.
        pub fn poll_ready_bgra_nonblocking(&mut self) -> windows::core::Result<ThumbnailGpuPollOutcome> {
            self.poll_slot_internal(D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32)
        }

        /// Leitura bloqueante de slot STAGING usada exclusivamente em testes de hardware (`#[ignore]`).
        pub fn readback_ready_bgra_blocking_for_test(
            &mut self,
        ) -> windows::core::Result<ThumbnailGpuPollOutcome> {
            self.poll_slot_internal(0)
        }

        fn poll_slot_internal(
            &mut self,
            map_flags: u32,
        ) -> windows::core::Result<ThumbnailGpuPollOutcome> {
            let mut oldest_idx: Option<usize> = None;
            let mut oldest_ts: u64 = u64::MAX;
            for (idx, slot) in self.staging_slots.iter().enumerate() {
                if let Some(meta) = slot.in_flight {
                    if meta.timestamp_ms <= oldest_ts {
                        oldest_ts = meta.timestamp_ms;
                        oldest_idx = Some(idx);
                    }
                }
            }

            let Some(slot_index) = oldest_idx else {
                return Ok(ThumbnailGpuPollOutcome::Idle);
            };

            let staging_res: ID3D11Resource = self.staging_slots[slot_index].texture.cast()?;
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            let map_res = unsafe {
                self.context
                    .Map(&staging_res, 0, D3D11_MAP_READ, map_flags, Some(&mut mapped))
            };

            match map_res {
                Ok(()) => {}
                Err(err) if err.code() == DXGI_ERROR_WAS_STILL_DRAWING => {
                    return Ok(ThumbnailGpuPollOutcome::StillDrawing { slot_index });
                }
                Err(err) => return Err(err),
            }

            let row_pitch = mapped.RowPitch as usize;
            let copy_res = if mapped.pData.is_null() {
                Err("ponteiro nulo em D3D11_MAPPED_SUBRESOURCE".to_string())
            } else {
                let total_bytes = row_pitch.saturating_mul(THUMBNAIL_HEIGHT as usize);
                let src_slice = unsafe {
                    std::slice::from_raw_parts(mapped.pData.cast::<u8>(), total_bytes)
                };
                copy_bgra_rows_with_pitch(src_slice, row_pitch, THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT)
            };

            // Sempre executa `Unmap` antes de entregar os bytes ao worker JPEG/WIC (seção 10).
            unsafe {
                self.context.Unmap(&staging_res, 0);
            }

            let meta = self.staging_slots[slot_index]
                .in_flight
                .take()
                .ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            let bgra_bytes = copy_res.map_err(|_| windows::core::Error::from(E_FAIL))?;

            Ok(ThumbnailGpuPollOutcome::Ready {
                slot_index,
                meta,
                width: THUMBNAIL_WIDTH,
                height: THUMBNAIL_HEIGHT,
                bgra_bytes,
            })
        }

        pub fn device(&self) -> &ID3D11Device {
            &self.device
        }
    }
}

#[cfg(windows)]
pub use win_processor::{ConvertedNv12Frame, D3D11ThumbnailScaler, D3D11VideoProcessorPipeline};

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
