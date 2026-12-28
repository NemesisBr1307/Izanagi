#define WIN32_LEAN_AND_MEAN
#define NOMINMAX

#include <windows.h>
#include <objbase.h>
#include <oleauto.h>
#include <d3d11.h>
#include <d3d10.h>
#include <dxgi.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mftransform.h>
#include <mferror.h>
#include <icodecapi.h>
#include <codecapi.h>
#include <wrl/client.h>

#include <algorithm>
#include <array>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <deque>
#include <string>
#include <thread>
#include <vector>

using Microsoft::WRL::ComPtr;

struct MfEncoderConfig {
    uint32_t out_width;
    uint32_t out_height;
    uint32_t fps;
    uint32_t bitrate_bps;
    uint8_t low_latency_preset;
    uint8_t hw_only;
    uint8_t crop_ultrawide_16_9;
};

struct MfEncoderInfo {
    uint8_t is_hardware;
    char encoder_name[128];
};

namespace {

void write_err(char* buf, uint32_t cap, const char* msg) {
    if (!buf || cap == 0) return;
    std::snprintf(buf, cap, "%s", msg ? msg : "Unknown error");
}

void write_hr_err(char* buf, uint32_t cap, const char* prefix, HRESULT hr) {
    if (!buf || cap == 0) return;
    std::snprintf(buf, cap, "%s (HRESULT=0x%08X)", prefix, static_cast<unsigned int>(hr));
}

std::string wide_to_utf8(const wchar_t* wstr) {
    if (!wstr || !*wstr) return {};
    int len = WideCharToMultiByte(CP_UTF8, 0, wstr, -1, nullptr, 0, nullptr, nullptr);
    if (len <= 1) return {};
    std::string out(static_cast<size_t>(len - 1), '\0');
    WideCharToMultiByte(CP_UTF8, 0, wstr, -1, out.data(), len, nullptr, nullptr);
    return out;
}

std::string to_lower_ascii(std::string s) {
    for (char& ch : s) {
        if (ch >= 'A' && ch <= 'Z') {
            ch = static_cast<char>(ch - 'A' + 'a');
        }
    }
    return s;
}

int get_hw_mft_rank(IMFActivate* act) {
    if (!act) return 99;
    wchar_t name_buf[256] = {};
    UINT32 name_len = 0;
    if (FAILED(act->GetString(MFT_FRIENDLY_NAME_Attribute, name_buf, 255, &name_len))) {
        return 10;
    }
    std::string lower = to_lower_ascii(wide_to_utf8(name_buf));
    if (lower.find("nvidia") != std::string::npos || lower.find("nvenc") != std::string::npos) {
        return 0;
    }
    if (lower.find("amd") != std::string::npos || lower.find("amf") != std::string::npos || lower.find("radeon") != std::string::npos) {
        return 1;
    }
    if (lower.find("intel") != std::string::npos || lower.find("quick") != std::string::npos || lower.find("qsv") != std::string::npos) {
        return 2;
    }
    return 3;
}

bool mft_name_requires_specific_vendor(const std::string& mft_name, uint32_t device_vendor_id) {
    if (device_vendor_id == 0) return false;
    std::string lower = to_lower_ascii(mft_name);
    if ((lower.find("nvidia") != std::string::npos || lower.find("nvenc") != std::string::npos) && device_vendor_id != 0x10DEu) {
        return true;
    }
    if ((lower.find("amd") != std::string::npos || lower.find("amf") != std::string::npos || lower.find("radeon") != std::string::npos) && device_vendor_id != 0x1002u) {
        return true;
    }
    if ((lower.find("intel") != std::string::npos || lower.find("quick") != std::string::npos || lower.find("qsv") != std::string::npos) && device_vendor_id != 0x8086u) {
        return true;
    }
    return false;
}

bool contains_idr_nalu(const uint8_t* data, size_t len) {
    if (!data || len < 5) return false;
    size_t i = 0;
    while (i + 4 < len) {
        if (data[i] == 0x00 && data[i + 1] == 0x00) {
            size_t sc_len = 0;
            if (data[i + 2] == 0x01) {
                sc_len = 3;
            } else if (i + 3 < len && data[i + 2] == 0x00 && data[i + 3] == 0x01) {
                sc_len = 4;
            }
            if (sc_len > 0 && i + sc_len < len) {
                uint8_t nal_type = data[i + sc_len] & 0x1F;
                if (nal_type == 5) {
                    return true;
                }
                i += sc_len + 1;
                continue;
            }
        }
        ++i;
    }
    return false;
}

void scan_annexb_param_sets(
    const uint8_t* data,
    size_t len,
    std::vector<uint8_t>& cached_sps,
    std::vector<uint8_t>& cached_pps,
    bool& has_sps_in_frame,
    bool& has_pps_in_frame,
    bool& has_idr_in_frame
) {
    has_sps_in_frame = false;
    has_pps_in_frame = false;
    has_idr_in_frame = false;
    if (!data || len < 4) return;

    struct NalSpan {
        size_t start;
        size_t sc_len;
        size_t end;
    };
    std::vector<NalSpan> spans;
    size_t i = 0;
    while (i + 3 < len) {
        size_t sc_len = 0;
        if (data[i] == 0x00 && data[i + 1] == 0x00) {
            if (data[i + 2] == 0x01) {
                sc_len = 3;
            } else if (i + 3 < len && data[i + 2] == 0x00 && data[i + 3] == 0x01) {
                sc_len = 4;
            }
        }
        if (sc_len > 0) {
            if (!spans.empty()) {
                spans.back().end = i;
            }
            spans.push_back({ i, sc_len, len });
            i += sc_len;
        } else {
            ++i;
        }
    }

    for (const auto& s : spans) {
        size_t hdr_pos = s.start + s.sc_len;
        if (hdr_pos >= s.end) continue;
        uint8_t nal_type = data[hdr_pos] & 0x1F;
        if (nal_type == 7) {
            has_sps_in_frame = true;
            cached_sps.assign(data + s.start, data + s.end);
        } else if (nal_type == 8) {
            has_pps_in_frame = true;
            cached_pps.assign(data + s.start, data + s.end);
        } else if (nal_type == 5) {
            has_idr_in_frame = true;
        }
    }
}

void set_codec_u32(ICodecAPI* api, const GUID& prop, uint32_t val) {
    if (!api) return;
    VARIANT v;
    VariantInit(&v);
    v.vt = VT_UI4;
    v.ulVal = val;
    api->SetValue(&prop, &v);
    VariantClear(&v);
}

void set_codec_bool(ICodecAPI* api, const GUID& prop, bool val) {
    if (!api) return;
    VARIANT v;
    VariantInit(&v);
    v.vt = VT_BOOL;
    v.boolVal = val ? VARIANT_TRUE : VARIANT_FALSE;
    api->SetValue(&prop, &v);
    VariantClear(&v);
}

struct MfH264Encoder {
    static constexpr size_t kNv12RingSize = 6;

    struct Nv12Slot {
        ComPtr<ID3D11Texture2D> tex;
        ComPtr<ID3D11VideoProcessorOutputView> out_view;
    };

    struct QueuedFrame {
        std::vector<uint8_t> data;
        bool is_key = false;
    };

    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    ComPtr<ID3D11VideoDevice> video_device;
    ComPtr<ID3D11VideoContext> video_context;
    ComPtr<ID3D11VideoProcessorEnumerator> vp_enum;
    ComPtr<ID3D11VideoProcessor> vp;
    std::array<Nv12Slot, kNv12RingSize> nv12_ring;
    size_t nv12_ring_idx = 0;
    ComPtr<ID3D11Texture2D> vp_fallback_tex;
    ComPtr<ID3D11Texture2D> nv12_staging;

    ComPtr<IMFDXGIDeviceManager> dxgi_mgr;
    UINT dxgi_reset_token = 0;
    ComPtr<IMFTransform> mft;
    ComPtr<IMFMediaEventGenerator> event_gen;
    ComPtr<ICodecAPI> codec_api;

    uint32_t vp_in_w = 0;
    uint32_t vp_in_h = 0;
    uint32_t out_w = 0;
    uint32_t out_h = 0;
    uint32_t fps = 60;
    uint32_t bitrate_bps = 12000000;
    uint8_t low_latency_preset = 1;
    uint8_t hw_only = 0;
    uint8_t crop_ultrawide_16_9 = 0;
    uint32_t device_vendor_id = 0;

    bool mf_started = false;
    bool is_hardware = false;
    bool is_async = false;
    bool d3d11_aware = false;
    bool mft_provides_samples = false;
    bool pending_force_keyframe = false;
    DWORD out_buf_size = 0;
    uint32_t pending_need_input = 0;
    uint32_t stalled_input_ticks = 0;
    std::string encoder_name;
    std::vector<uint8_t> cached_sps;
    std::vector<uint8_t> cached_pps;
    std::deque<QueuedFrame> pending_outputs;

    void apply_codec_settings(ICodecAPI* api) const {
        if (!api) return;
        const uint32_t max_bps = std::min<uint32_t>(50000000u, bitrate_bps + bitrate_bps / 5);
        const uint32_t vbv_bytes = std::clamp<uint32_t>(bitrate_bps / 56u, 32768u, 750000u);
        // Use CBR with a ~140ms VBV buffer (max 750 KB) to prevent large IDR/motion bursts from stalling TCP/Wi-Fi.
        set_codec_u32(api, CODECAPI_AVEncCommonRateControlMode, static_cast<uint32_t>(eAVEncCommonRateControlMode_CBR));
        set_codec_u32(api, CODECAPI_AVEncCommonMeanBitRate, bitrate_bps);
        set_codec_u32(api, CODECAPI_AVEncCommonMaxBitRate, max_bps);
        set_codec_u32(api, CODECAPI_AVEncCommonBufferSize, vbv_bytes);
        set_codec_bool(api, CODECAPI_AVEncCommonLowLatency, true);
        set_codec_bool(api, CODECAPI_AVLowLatencyMode, true);
        set_codec_u32(api, CODECAPI_AVEncMPVGOPSize, std::max<uint32_t>(180u, fps * 4u));
        set_codec_u32(api, CODECAPI_AVEncMPVDefaultBPictureCount, 0);
        set_codec_u32(api, CODECAPI_AVEncCommonQualityVsSpeed, low_latency_preset ? 33u : 50u);
    }

    void extract_sequence_header_from_mft(IMFTransform* target_mft) {
        if (!target_mft) return;
        ComPtr<IMFMediaType> cur_out;
        if (FAILED(target_mft->GetOutputCurrentType(0, &cur_out)) || !cur_out) {
            return;
        }
        UINT32 seq_len = 0;
        if (SUCCEEDED(cur_out->GetBlobSize(MF_MT_MPEG_SEQUENCE_HEADER, &seq_len)) && seq_len >= 4 && seq_len <= 4096) {
            std::vector<uint8_t> seq(seq_len);
            if (SUCCEEDED(cur_out->GetBlob(MF_MT_MPEG_SEQUENCE_HEADER, seq.data(), seq_len, &seq_len))) {
                bool s = false, p = false, k = false;
                scan_annexb_param_sets(seq.data(), seq_len, cached_sps, cached_pps, s, p, k);
            }
        }
    }

    ~MfH264Encoder() {
        if (mft) {
            mft->ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            mft->ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            ComPtr<IMFShutdown> shutdown;
            if (SUCCEEDED(mft.As(&shutdown)) && shutdown) {
                shutdown->Shutdown();
            }
        }
        pending_outputs.clear();
        mft.Reset();
        event_gen.Reset();
        codec_api.Reset();
        dxgi_mgr.Reset();
        for (auto& slot : nv12_ring) {
            slot.out_view.Reset();
            slot.tex.Reset();
        }
        vp.Reset();
        vp_enum.Reset();
        vp_fallback_tex.Reset();
        nv12_staging.Reset();
        video_context.Reset();
        video_device.Reset();
        context.Reset();
        device.Reset();
        if (mf_started) {
            MFShutdown();
            mf_started = false;
        }
    }

    bool ensure_video_processor(uint32_t in_w, uint32_t in_h, char* err_buf, uint32_t err_cap) {
        if (in_w < 2 || in_h < 2) {
            write_err(err_buf, err_cap, "Invalid input dimensions for VideoProcessor");
            return false;
        }
        bool ring_ready = true;
        for (const auto& slot : nv12_ring) {
            if (!slot.tex || !slot.out_view) {
                ring_ready = false;
                break;
            }
        }
        if (vp && vp_in_w == in_w && vp_in_h == in_h && ring_ready) {
            return true;
        }

        for (auto& slot : nv12_ring) {
            slot.out_view.Reset();
        }
        vp.Reset();
        vp_enum.Reset();

        D3D11_VIDEO_PROCESSOR_CONTENT_DESC desc = {};
        desc.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
        desc.InputWidth = in_w;
        desc.InputHeight = in_h;
        desc.OutputWidth = out_w;
        desc.OutputHeight = out_h;
        desc.Usage = D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;

        HRESULT hr = video_device->CreateVideoProcessorEnumerator(&desc, &vp_enum);
        if (FAILED(hr)) {
            write_hr_err(err_buf, err_cap, "CreateVideoProcessorEnumerator failed", hr);
            return false;
        }

        hr = video_device->CreateVideoProcessor(vp_enum.Get(), 0, &vp);
        if (FAILED(hr)) {
            write_hr_err(err_buf, err_cap, "CreateVideoProcessor failed", hr);
            return false;
        }

        video_context->VideoProcessorSetStreamFrameFormat(vp.Get(), 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        video_context->VideoProcessorSetStreamAutoProcessingMode(vp.Get(), 0, FALSE);

        D3D11_VIDEO_PROCESSOR_COLOR_SPACE in_cs = {};
        in_cs.Usage = 0;
        in_cs.RGB_Range = 0; // Full 0-255 desktop RGB
        in_cs.YCbCr_Matrix = 1; // BT.709
        in_cs.YCbCr_xvYCC = 0;
        in_cs.Nominal_Range = 2; // D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255
        video_context->VideoProcessorSetStreamColorSpace(vp.Get(), 0, &in_cs);

        D3D11_VIDEO_PROCESSOR_COLOR_SPACE out_cs = {};
        out_cs.Usage = 0;
        out_cs.RGB_Range = 0;
        out_cs.YCbCr_Matrix = 1; // BT.709
        out_cs.YCbCr_xvYCC = 0;
        out_cs.Nominal_Range = 1; // D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235
        video_context->VideoProcessorSetOutputColorSpace(vp.Get(), &out_cs);

        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC out_view_desc = {};
        out_view_desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
        out_view_desc.Texture2D.MipSlice = 0;

        for (auto& slot : nv12_ring) {
            if (!slot.tex) {
                D3D11_TEXTURE2D_DESC tex_desc = {};
                tex_desc.Width = out_w;
                tex_desc.Height = out_h;
                tex_desc.MipLevels = 1;
                tex_desc.ArraySize = 1;
                tex_desc.Format = DXGI_FORMAT_NV12;
                tex_desc.SampleDesc.Count = 1;
                tex_desc.Usage = D3D11_USAGE_DEFAULT;
                tex_desc.BindFlags = D3D11_BIND_RENDER_TARGET;

                hr = device->CreateTexture2D(&tex_desc, nullptr, &slot.tex);
                if (FAILED(hr)) {
                    write_hr_err(err_buf, err_cap, "CreateTexture2D NV12 failed", hr);
                    return false;
                }
            }

            hr = video_device->CreateVideoProcessorOutputView(slot.tex.Get(), vp_enum.Get(), &out_view_desc, &slot.out_view);
            if (FAILED(hr)) {
                write_hr_err(err_buf, err_cap, "CreateVideoProcessorOutputView failed", hr);
                return false;
            }
        }

        vp_in_w = in_w;
        vp_in_h = in_h;
        return true;
    }

    bool convert_bgra_to_nv12(ID3D11Texture2D* src_bgra, uint32_t in_w, uint32_t in_h, Nv12Slot& dst_slot, char* err_buf, uint32_t err_cap) {
        D3D11_TEXTURE2D_DESC src_desc = {};
        src_bgra->GetDesc(&src_desc);
        if (src_desc.Width < 2 || src_desc.Height < 2) {
            write_err(err_buf, err_cap, "Invalid source texture dimensions");
            return false;
        }

        if (!ensure_video_processor(src_desc.Width, src_desc.Height, err_buf, err_cap)) {
            return false;
        }

        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC in_view_desc = {};
        in_view_desc.FourCC = 0;
        in_view_desc.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
        in_view_desc.Texture2D.MipSlice = 0;
        in_view_desc.Texture2D.ArraySlice = 0;

        ComPtr<ID3D11VideoProcessorInputView> in_view;
        HRESULT hr = video_device->CreateVideoProcessorInputView(src_bgra, vp_enum.Get(), &in_view_desc, &in_view);
        if (FAILED(hr)) {
            bool need_fb = !vp_fallback_tex;
            if (vp_fallback_tex) {
                D3D11_TEXTURE2D_DESC fb_desc = {};
                vp_fallback_tex->GetDesc(&fb_desc);
                if (fb_desc.Width != src_desc.Width || fb_desc.Height != src_desc.Height || fb_desc.Format != src_desc.Format) {
                    need_fb = true;
                }
            }
            if (need_fb) {
                vp_fallback_tex.Reset();
                D3D11_TEXTURE2D_DESC fb_desc = {};
                fb_desc.Width = src_desc.Width;
                fb_desc.Height = src_desc.Height;
                fb_desc.MipLevels = 1;
                fb_desc.ArraySize = 1;
                fb_desc.Format = src_desc.Format;
                fb_desc.SampleDesc.Count = 1;
                fb_desc.Usage = D3D11_USAGE_DEFAULT;
                fb_desc.BindFlags = D3D11_BIND_RENDER_TARGET;
                device->CreateTexture2D(&fb_desc, nullptr, &vp_fallback_tex);
            }
            if (vp_fallback_tex) {
                context->CopyResource(vp_fallback_tex.Get(), src_bgra);
                hr = video_device->CreateVideoProcessorInputView(vp_fallback_tex.Get(), vp_enum.Get(), &in_view_desc, &in_view);
            }
        }
        if (FAILED(hr)) {
            char detail[160] = {};
            std::snprintf(
                detail,
                sizeof(detail),
                "CreateVideoProcessorInputView failed (fmt=%u bind=0x%X usage=%u)",
                static_cast<unsigned int>(src_desc.Format),
                static_cast<unsigned int>(src_desc.BindFlags),
                static_cast<unsigned int>(src_desc.Usage)
            );
            write_hr_err(err_buf, err_cap, detail, hr);
            return false;
        }

        uint32_t eff_w = std::min<uint32_t>(std::max<uint32_t>(2u, in_w), src_desc.Width);
        uint32_t eff_h = std::min<uint32_t>(std::max<uint32_t>(2u, in_h), src_desc.Height);
        uint32_t src_left = 0;
        uint32_t src_right = eff_w;
        if (
            crop_ultrawide_16_9 != 0 &&
            static_cast<uint64_t>(eff_w) * 9ULL >
                static_cast<uint64_t>(eff_h) * 16ULL + static_cast<uint64_t>(eff_h) / 2ULL
        ) {
            uint32_t target_w = static_cast<uint32_t>((static_cast<uint64_t>(eff_h) * 16ULL) / 9ULL);
            target_w &= ~1u;
            if (target_w >= 16u && target_w < eff_w) {
                uint32_t margin = (eff_w - target_w) / 2u;
                src_left = margin & ~1u;
                src_right = std::min<uint32_t>(src_left + target_w, eff_w);
                if (src_right <= src_left + 1u) {
                    src_left = 0;
                    src_right = eff_w;
                }
            }
        }
        // Strictly clamp to incoming texture bounds every frame so mid-stream window resizes never trigger E_INVALIDARG.
        uint32_t max_left = src_desc.Width > 2u ? (src_desc.Width - 2u) : 0u;
        src_left = std::min<uint32_t>(src_left, max_left);
        src_right = std::clamp<uint32_t>(src_right, src_left + 2u, src_desc.Width);
        uint32_t src_bottom = std::clamp<uint32_t>(eff_h, 2u, src_desc.Height);

        RECT src_rect = {
            static_cast<LONG>(src_left),
            0,
            static_cast<LONG>(src_right),
            static_cast<LONG>(src_bottom)
        };
        RECT dst_rect = { 0, 0, static_cast<LONG>(out_w), static_cast<LONG>(out_h) };
        video_context->VideoProcessorSetStreamSourceRect(vp.Get(), 0, TRUE, &src_rect);
        video_context->VideoProcessorSetStreamDestRect(vp.Get(), 0, TRUE, &dst_rect);
        video_context->VideoProcessorSetOutputTargetRect(vp.Get(), TRUE, &dst_rect);

        D3D11_VIDEO_PROCESSOR_STREAM stream = {};
        stream.Enable = TRUE;
        stream.OutputIndex = 0;
        stream.InputFrameOrField = 0;
        stream.pInputSurface = in_view.Get();

        hr = video_context->VideoProcessorBlt(vp.Get(), dst_slot.out_view.Get(), 0, 1, &stream);
        if (FAILED(hr)) {
            write_hr_err(err_buf, err_cap, "VideoProcessorBlt failed", hr);
            return false;
        }

        if (d3d11_aware) {
            // Ensure VideoProcessor commands are flushed to GPU queue before Async NVENC/AMF/QSV reads dst_slot.tex
            context->Flush();
        }

        return true;
    }

    static void shutdown_mft_instance(const ComPtr<IMFTransform>& target_mft) {
        if (!target_mft) return;
        ComPtr<IMFShutdown> shutdown;
        if (SUCCEEDED(target_mft.As(&shutdown)) && shutdown) {
            shutdown->Shutdown();
        }
    }

    bool configure_mft(IMFActivate* activate, bool hw_candidate, bool allow_d3d11, char* err_buf, uint32_t err_cap) {
        mft.Reset();
        event_gen.Reset();
        codec_api.Reset();
        dxgi_mgr.Reset();
        dxgi_reset_token = 0;
        is_async = false;
        d3d11_aware = false;
        is_hardware = false;
        mft_provides_samples = false;
        pending_force_keyframe = false;
        out_buf_size = 0;
        pending_need_input = 0;
        pending_outputs.clear();
        encoder_name.clear();

        ComPtr<IMFTransform> cand_mft;
        HRESULT hr = activate->ActivateObject(IID_PPV_ARGS(&cand_mft));
        if (FAILED(hr) || !cand_mft) {
            write_hr_err(err_buf, err_cap, "ActivateObject IMFTransform failed", hr);
            return false;
        }

        wchar_t name_buf[256] = {};
        UINT32 name_len = 0;
        if (SUCCEEDED(activate->GetString(MFT_FRIENDLY_NAME_Attribute, name_buf, 255, &name_len))) {
            encoder_name = wide_to_utf8(name_buf);
        }
        if (encoder_name.empty()) {
            encoder_name = hw_candidate ? "Media Foundation H.264 HW MFT" : "Microsoft H.264 MFT";
        }

        ComPtr<IMFAttributes> attrs;
        UINT32 async_flag = 0;
        UINT32 d3d11_flag = 0;
        if (SUCCEEDED(cand_mft->GetAttributes(&attrs)) && attrs) {
            attrs->GetUINT32(MF_TRANSFORM_ASYNC, &async_flag);
            if (async_flag != 0) {
                hr = attrs->SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK, 1);
                if (FAILED(hr)) {
                    write_hr_err(err_buf, err_cap, "Failed to unlock async MFT", hr);
                    shutdown_mft_instance(cand_mft);
                    return false;
                }
            }
            attrs->GetUINT32(MF_SA_D3D11_AWARE, &d3d11_flag);
        }

        is_async = (async_flag != 0);
        const bool vendor_mismatch = hw_candidate && mft_name_requires_specific_vendor(encoder_name, device_vendor_id);
        d3d11_aware = allow_d3d11 && (d3d11_flag != 0) && !vendor_mismatch;
        is_hardware = hw_candidate;

        if (d3d11_aware) {
            hr = MFCreateDXGIDeviceManager(&dxgi_reset_token, &dxgi_mgr);
            if (SUCCEEDED(hr) && dxgi_mgr) {
                hr = dxgi_mgr->ResetDevice(device.Get(), dxgi_reset_token);
                if (SUCCEEDED(hr)) {
                    hr = cand_mft->ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, reinterpret_cast<ULONG_PTR>(dxgi_mgr.Get()));
                    if (FAILED(hr)) {
                        dxgi_mgr.Reset();
                        d3d11_aware = false;
                    }
                } else {
                    dxgi_mgr.Reset();
                    d3d11_aware = false;
                }
            } else {
                d3d11_aware = false;
            }
        }

        ComPtr<ICodecAPI> cand_codec;
        if (SUCCEEDED(cand_mft.As(&cand_codec)) && cand_codec) {
            apply_codec_settings(cand_codec.Get());
        }

        ComPtr<IMFMediaType> out_mt;
        hr = MFCreateMediaType(&out_mt);
        if (FAILED(hr)) {
            write_hr_err(err_buf, err_cap, "MFCreateMediaType output failed", hr);
            shutdown_mft_instance(cand_mft);
            return false;
        }
        out_mt->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
        out_mt->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_H264);
        out_mt->SetUINT32(MF_MT_AVG_BITRATE, bitrate_bps);
        MFSetAttributeSize(out_mt.Get(), MF_MT_FRAME_SIZE, out_w, out_h);
        MFSetAttributeRatio(out_mt.Get(), MF_MT_FRAME_RATE, fps, 1);
        MFSetAttributeRatio(out_mt.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
        out_mt->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);

        static constexpr uint32_t kProfiles[] = { 66u, 77u, 100u };
        hr = E_FAIL;
        for (uint32_t prof : kProfiles) {
            out_mt->SetUINT32(MF_MT_MPEG2_PROFILE, prof);
            hr = cand_mft->SetOutputType(0, out_mt.Get(), 0);
            if (SUCCEEDED(hr)) break;
        }
        if (FAILED(hr)) {
            out_mt->DeleteItem(MF_MT_MPEG2_PROFILE);
            hr = cand_mft->SetOutputType(0, out_mt.Get(), 0);
        }
        if (FAILED(hr)) {
            write_hr_err(err_buf, err_cap, "MFT SetOutputType(H264) failed", hr);
            shutdown_mft_instance(cand_mft);
            return false;
        }

        auto try_set_nv12_input = [&](IMFMediaType* base_mt) -> HRESULT {
            if (!base_mt) return E_POINTER;
            MFSetAttributeSize(base_mt, MF_MT_FRAME_SIZE, out_w, out_h);
            MFSetAttributeRatio(base_mt, MF_MT_FRAME_RATE, fps, 1);
            MFSetAttributeRatio(base_mt, MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
            base_mt->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
            if (!d3d11_aware) {
                base_mt->SetUINT32(MF_MT_DEFAULT_STRIDE, out_w);
            }
            HRESULT set_hr = cand_mft->SetInputType(0, base_mt, 0);
            if (FAILED(set_hr) && !d3d11_aware) {
                base_mt->DeleteItem(MF_MT_DEFAULT_STRIDE);
                set_hr = cand_mft->SetInputType(0, base_mt, 0);
            }
            return set_hr;
        };

        hr = E_FAIL;
        for (DWORD idx = 0; idx < 32; ++idx) {
            ComPtr<IMFMediaType> avail;
            if (FAILED(cand_mft->GetInputAvailableType(0, idx, &avail)) || !avail) {
                break;
            }
            GUID sub = GUID_NULL;
            if (SUCCEEDED(avail->GetGUID(MF_MT_SUBTYPE, &sub)) && sub == MFVideoFormat_NV12) {
                hr = try_set_nv12_input(avail.Get());
                if (SUCCEEDED(hr)) {
                    break;
                }
            }
        }

        if (FAILED(hr)) {
            ComPtr<IMFMediaType> clean_in_mt;
            if (SUCCEEDED(MFCreateMediaType(&clean_in_mt)) && clean_in_mt) {
                clean_in_mt->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
                clean_in_mt->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_NV12);
                hr = try_set_nv12_input(clean_in_mt.Get());
            }
        }

        if (FAILED(hr)) {
            write_hr_err(err_buf, err_cap, "MFT SetInputType(NV12) failed", hr);
            shutdown_mft_instance(cand_mft);
            return false;
        }

        // Re-apply ICodecAPI settings AFTER SetOutputType/SetInputType because NVENC/AMF/QSV MFTs
        // may reset rate-control, GOP size, or B-frame defaults during media type negotiation.
        if (cand_codec) {
            apply_codec_settings(cand_codec.Get());
        }

        MFT_OUTPUT_STREAM_INFO out_info = {};
        hr = cand_mft->GetOutputStreamInfo(0, &out_info);
        if (FAILED(hr)) {
            write_hr_err(err_buf, err_cap, "GetOutputStreamInfo failed", hr);
            shutdown_mft_instance(cand_mft);
            return false;
        }
        mft_provides_samples = (out_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES)) != 0;
        out_buf_size = out_info.cbSize > 0 ? out_info.cbSize : (out_w * out_h * 2);

        if (is_async) {
            hr = cand_mft.As(&event_gen);
            if (FAILED(hr) || !event_gen) {
                write_hr_err(err_buf, err_cap, "Async MFT missing IMFMediaEventGenerator", hr);
                shutdown_mft_instance(cand_mft);
                return false;
            }
        }

        cand_mft->ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        cand_mft->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        cand_mft->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);

        mft = cand_mft;
        codec_api = cand_codec;
        pending_need_input = 0;
        cached_sps.clear();
        cached_pps.clear();
        extract_sequence_header_from_mft(mft.Get());
        return true;
    }

    bool init_encoder(char* err_buf, uint32_t err_cap) {
        MFT_REGISTER_TYPE_INFO out_info = { MFMediaType_Video, MFVideoFormat_H264 };

        auto try_enum = [&](UINT32 flags, bool hw_flag) -> bool {
            IMFActivate** activates = nullptr;
            UINT32 count = 0;
            HRESULT hr = MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, nullptr, &out_info, &activates, &count);
            if (FAILED(hr) || !activates || count == 0) {
                return false;
            }

            std::vector<ComPtr<IMFActivate>> sorted;
            sorted.reserve(count);
            for (UINT32 i = 0; i < count; ++i) {
                if (activates[i]) {
                    ComPtr<IMFActivate> act;
                    act.Attach(activates[i]);
                    sorted.push_back(std::move(act));
                }
            }
            CoTaskMemFree(activates);

            if (hw_flag) {
                std::stable_sort(sorted.begin(), sorted.end(), [](const ComPtr<IMFActivate>& a, const ComPtr<IMFActivate>& b) {
                    return get_hw_mft_rank(a.Get()) < get_hw_mft_rank(b.Get());
                });
            }

            for (const auto& act : sorted) {
                if (!act) continue;
                if (configure_mft(act.Get(), hw_flag, true, err_buf, err_cap)) {
                    return true;
                }
                if (hw_flag && configure_mft(act.Get(), true, false, err_buf, err_cap)) {
                    return true;
                }
            }
            return false;
        };

        for (int attempt = 0; attempt < 2; ++attempt) {
            if (try_enum(MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, true)) {
                return true;
            }
            if (try_enum(MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT, true)) {
                return true;
            }
            if (attempt == 0) {
                std::this_thread::sleep_for(std::chrono::milliseconds(40));
            }
        }

        if (hw_only != 0) {
            if (err_buf && err_cap > 0 && err_buf[0] == '\0') {
                write_err(err_buf, err_cap, "No hardware H.264 encoder MFT available");
            }
            return false;
        }

        if (try_enum(MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER, false)) {
            return true;
        }

        write_err(err_buf, err_cap, "No H.264 encoder MFT available in Windows Media Foundation");
        return false;
    }

    bool build_input_sample(int64_t pts_100ns, ID3D11Texture2D* nv12_src, ComPtr<IMFSample>& out_sample, char* err_buf, uint32_t err_cap) {
        HRESULT hr = MFCreateSample(&out_sample);
        if (FAILED(hr) || !out_sample) {
            write_hr_err(err_buf, err_cap, "MFCreateSample failed", hr);
            return false;
        }

        out_sample->SetSampleTime(pts_100ns);
        int64_t dur = 10000000LL / static_cast<int64_t>(std::max(1u, fps));
        out_sample->SetSampleDuration(dur);

        if (d3d11_aware) {
            ComPtr<IMFMediaBuffer> buf;
            hr = MFCreateDXGISurfaceBuffer(__uuidof(ID3D11Texture2D), nv12_src, 0, FALSE, &buf);
            if (FAILED(hr) || !buf) {
                write_hr_err(err_buf, err_cap, "MFCreateDXGISurfaceBuffer failed", hr);
                return false;
            }
            ComPtr<IMF2DBuffer> buf2d;
            if (SUCCEEDED(buf.As(&buf2d)) && buf2d) {
                DWORD contig_len = 0;
                if (SUCCEEDED(buf2d->GetContiguousLength(&contig_len)) && contig_len > 0) {
                    buf->SetCurrentLength(contig_len);
                }
            }
            out_sample->AddBuffer(buf.Get());
            return true;
        }

        if (!nv12_staging) {
            D3D11_TEXTURE2D_DESC st_desc = {};
            st_desc.Width = out_w;
            st_desc.Height = out_h;
            st_desc.MipLevels = 1;
            st_desc.ArraySize = 1;
            st_desc.Format = DXGI_FORMAT_NV12;
            st_desc.SampleDesc.Count = 1;
            st_desc.Usage = D3D11_USAGE_STAGING;
            st_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
            hr = device->CreateTexture2D(&st_desc, nullptr, &nv12_staging);
            if (FAILED(hr)) {
                write_hr_err(err_buf, err_cap, "CreateTexture2D NV12 staging failed", hr);
                return false;
            }
        }

        context->CopyResource(nv12_staging.Get(), nv12_src);
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        hr = context->Map(nv12_staging.Get(), 0, D3D11_MAP_READ, 0, &mapped);
        if (FAILED(hr)) {
            write_hr_err(err_buf, err_cap, "Map NV12 staging failed", hr);
            return false;
        }

        const uint32_t y_size = out_w * out_h;
        const uint32_t uv_size = out_w * (out_h / 2);
        const uint32_t total_size = y_size + uv_size;

        ComPtr<IMFMediaBuffer> buf;
        hr = MFCreateMemoryBuffer(total_size, &buf);
        if (SUCCEEDED(hr) && buf) {
            BYTE* dst = nullptr;
            if (SUCCEEDED(buf->Lock(&dst, nullptr, nullptr)) && dst) {
                const uint8_t* src = static_cast<const uint8_t*>(mapped.pData);
                for (uint32_t row = 0; row < out_h; ++row) {
                    std::memcpy(dst + row * out_w, src + row * mapped.RowPitch, out_w);
                }
                uint8_t* dst_uv = dst + y_size;
                const uint8_t* src_uv = src + out_h * mapped.RowPitch;
                for (uint32_t row = 0; row < out_h / 2; ++row) {
                    std::memcpy(dst_uv + row * out_w, src_uv + row * mapped.RowPitch, out_w);
                }
                buf->Unlock();
                buf->SetCurrentLength(total_size);
                out_sample->AddBuffer(buf.Get());
            }
        }

        context->Unmap(nv12_staging.Get(), 0);
        return SUCCEEDED(hr);
    }

    int32_t pull_one_into_queue(char* err_buf, uint32_t err_cap) {
        for (int attempt = 0; attempt < 2; ++attempt) {
            MFT_OUTPUT_DATA_BUFFER output_data = {};
            output_data.dwStreamID = 0;

            ComPtr<IMFSample> caller_sample;
            if (!mft_provides_samples) {
                HRESULT hr = MFCreateSample(&caller_sample);
                if (FAILED(hr) || !caller_sample) {
                    write_hr_err(err_buf, err_cap, "MFCreateSample output failed", hr);
                    return -1;
                }
                ComPtr<IMFMediaBuffer> buf;
                hr = MFCreateMemoryBuffer(out_buf_size, &buf);
                if (FAILED(hr) || !buf) {
                    write_hr_err(err_buf, err_cap, "MFCreateMemoryBuffer output failed", hr);
                    return -1;
                }
                caller_sample->AddBuffer(buf.Get());
                output_data.pSample = caller_sample.Get();
            }

            DWORD status = 0;
            HRESULT hr = mft->ProcessOutput(0, 1, &output_data, &status);
            if (output_data.pEvents) {
                output_data.pEvents->Release();
                output_data.pEvents = nullptr;
            }

            ComPtr<IMFSample> produced_sample;
            if (mft_provides_samples && output_data.pSample) {
                produced_sample.Attach(output_data.pSample);
                output_data.pSample = nullptr;
            } else if (!mft_provides_samples) {
                produced_sample = caller_sample;
            }

            if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) {
                return 0;
            }
            if (hr == MF_E_TRANSFORM_STREAM_CHANGE) {
                ComPtr<IMFMediaType> new_out;
                if (SUCCEEDED(mft->GetOutputAvailableType(0, 0, &new_out)) && new_out) {
                    mft->SetOutputType(0, new_out.Get(), 0);
                    MFT_OUTPUT_STREAM_INFO oi = {};
                    if (SUCCEEDED(mft->GetOutputStreamInfo(0, &oi))) {
                        mft_provides_samples = (oi.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES)) != 0;
                        if (oi.cbSize > 0) out_buf_size = oi.cbSize;
                    }
                    extract_sequence_header_from_mft(mft.Get());
                }
                continue;
            }
            if (FAILED(hr)) {
                write_hr_err(err_buf, err_cap, "ProcessOutput failed", hr);
                return -1;
            }

            if (!produced_sample) {
                return 0;
            }

            ComPtr<IMFMediaBuffer> contig_buf;
            hr = produced_sample->ConvertToContiguousBuffer(&contig_buf);
            if (FAILED(hr) || !contig_buf) {
                write_hr_err(err_buf, err_cap, "ConvertToContiguousBuffer failed", hr);
                return -1;
            }

            BYTE* data = nullptr;
            DWORD cur_len = 0;
            hr = contig_buf->Lock(&data, nullptr, &cur_len);
            if (FAILED(hr) || !data) {
                write_hr_err(err_buf, err_cap, "Output buffer Lock failed", hr);
                return -1;
            }

            if (cur_len == 0) {
                contig_buf->Unlock();
                return 0;
            }

            bool has_sps = false;
            bool has_pps = false;
            bool has_idr = false;
            scan_annexb_param_sets(data, cur_len, cached_sps, cached_pps, has_sps, has_pps, has_idr);

            bool is_key = false;
            UINT32 clean_point = 0;
            if (SUCCEEDED(produced_sample->GetUINT32(MFSampleExtension_CleanPoint, &clean_point)) && clean_point != 0) {
                is_key = true;
            } else if (has_idr || contains_idr_nalu(data, cur_len)) {
                is_key = true;
            }

            QueuedFrame qf;
            qf.is_key = is_key;
            if (is_key && (!has_sps || !has_pps) && !cached_sps.empty() && !cached_pps.empty()) {
                qf.data.reserve(cached_sps.size() + cached_pps.size() + cur_len);
                qf.data.insert(qf.data.end(), cached_sps.begin(), cached_sps.end());
                qf.data.insert(qf.data.end(), cached_pps.begin(), cached_pps.end());
            } else {
                qf.data.reserve(cur_len);
            }
            qf.data.insert(qf.data.end(), data, data + cur_len);

            contig_buf->Unlock();

            pending_outputs.push_back(std::move(qf));
            return 1;
        }
        return 0;
    }

    int32_t pop_queued_output(
        uint8_t* out_buf,
        uint32_t out_cap,
        uint32_t* out_len,
        uint8_t* out_is_keyframe
    ) {
        if (pending_outputs.empty()) {
            if (out_len) *out_len = 0;
            if (out_is_keyframe) *out_is_keyframe = 0;
            return 0;
        }
        QueuedFrame front = std::move(pending_outputs.front());
        pending_outputs.pop_front();
        uint32_t copy_len = std::min<uint32_t>(static_cast<uint32_t>(front.data.size()), out_cap);
        if (copy_len > 0 && out_buf) {
            std::memcpy(out_buf, front.data.data(), copy_len);
        }
        if (out_len) *out_len = copy_len;
        if (out_is_keyframe) *out_is_keyframe = front.is_key ? 1 : 0;
        return copy_len > 0 ? 1 : 0;
    }

    HRESULT pump_async_events(char* err_buf, uint32_t err_cap) {
        if (!event_gen) return S_OK;
        for (int spin = 0; spin < 32; ++spin) {
            ComPtr<IMFMediaEvent> ev;
            HRESULT ehr = event_gen->GetEvent(MF_EVENT_FLAG_NO_WAIT, &ev);
            if (ehr == MF_E_NO_EVENTS_AVAILABLE) {
                break;
            }
            if (FAILED(ehr)) {
                write_hr_err(err_buf, err_cap, "Async MFT GetEvent failed", ehr);
                return ehr;
            }
            MediaEventType ev_type = MEUnknown;
            if (SUCCEEDED(ev->GetType(&ev_type))) {
                if (ev_type == METransformNeedInput) {
                    ++pending_need_input;
                } else if (ev_type == METransformHaveOutput) {
                    int32_t res = pull_one_into_queue(err_buf, err_cap);
                    if (res < 0) return E_FAIL;
                } else if (ev_type == MEError) {
                    HRESULT ev_st = E_FAIL;
                    ev->GetStatus(&ev_st);
                    write_hr_err(
                        err_buf,
                        err_cap,
                        "Async MFT MEError event",
                        FAILED(ev_st) ? ev_st : E_FAIL
                    );
                    return FAILED(ev_st) ? ev_st : E_FAIL;
                }
            }
        }
        return S_OK;
    }

    int32_t poll_output(
        uint8_t* out_buf,
        uint32_t out_cap,
        uint32_t* out_len,
        uint8_t* out_is_keyframe,
        char* err_buf,
        uint32_t err_cap
    ) {
        if (out_len) *out_len = 0;
        if (out_is_keyframe) *out_is_keyframe = 0;
        if (pending_outputs.empty() && is_async) {
            if (FAILED(pump_async_events(err_buf, err_cap))) {
                return -1;
            }
        }
        return pop_queued_output(out_buf, out_cap, out_len, out_is_keyframe);
    }

    int32_t encode_frame(
        ID3D11Texture2D* src_bgra,
        uint32_t src_w,
        uint32_t src_h,
        int64_t pts_100ns,
        uint8_t force_keyframe,
        uint8_t* out_buf,
        uint32_t out_cap,
        uint32_t* out_len,
        uint8_t* out_is_keyframe,
        char* err_buf,
        uint32_t err_cap
    ) {
        if (out_len) *out_len = 0;
        if (out_is_keyframe) *out_is_keyframe = 0;
        if (force_keyframe) {
            pending_force_keyframe = true;
        }

        Nv12Slot& active_slot = nv12_ring[nv12_ring_idx];
        if (!convert_bgra_to_nv12(src_bgra, src_w, src_h, active_slot, err_buf, err_cap)) {
            return -1;
        }

        ComPtr<IMFSample> in_sample;
        if (!build_input_sample(pts_100ns, active_slot.tex.Get(), in_sample, err_buf, err_cap)) {
            return -1;
        }

        if (!is_async) {
            if (pending_force_keyframe && codec_api) {
                set_codec_u32(codec_api.Get(), CODECAPI_AVEncVideoForceKeyFrame, 1);
                pending_force_keyframe = false;
            }
            HRESULT hr = mft->ProcessInput(0, in_sample.Get(), 0);
            if (FAILED(hr)) {
                write_hr_err(err_buf, err_cap, "Sync MFT ProcessInput failed", hr);
                return -1;
            }
            nv12_ring_idx = (nv12_ring_idx + 1) % kNv12RingSize;

            while (true) {
                int32_t res = pull_one_into_queue(err_buf, err_cap);
                if (res < 0) return -1;
                if (res == 0) break;
            }
            return pop_queued_output(out_buf, out_cap, out_len, out_is_keyframe);
        }

        auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(6);
        while (pending_need_input == 0) {
            if (FAILED(pump_async_events(err_buf, err_cap))) {
                return -1;
            }
            if (pending_need_input > 0) break;
            if (std::chrono::steady_clock::now() >= deadline) {
                ++stalled_input_ticks;
                int32_t queued = pop_queued_output(out_buf, out_cap, out_len, out_is_keyframe);
                if (queued > 0) {
                    stalled_input_ticks = 0;
                    return queued;
                }
                if (stalled_input_ticks >= 120) {
                    write_err(err_buf, err_cap, "Async MFT input stalled");
                    return -1;
                }
                return 0;
            }
            std::this_thread::sleep_for(std::chrono::microseconds(250));
        }
        stalled_input_ticks = 0;

        bool applied_kf = false;
        if (pending_force_keyframe && codec_api) {
            set_codec_u32(codec_api.Get(), CODECAPI_AVEncVideoForceKeyFrame, 1);
            pending_force_keyframe = false;
            applied_kf = true;
        }

        --pending_need_input;
        HRESULT hr = mft->ProcessInput(0, in_sample.Get(), 0);
        if (hr == MF_E_NOTACCEPTING) {
            pending_need_input = 0;
            if (applied_kf) pending_force_keyframe = true;
            if (FAILED(pump_async_events(err_buf, err_cap))) {
                return -1;
            }
            return pop_queued_output(out_buf, out_cap, out_len, out_is_keyframe);
        }
        if (FAILED(hr)) {
            write_hr_err(err_buf, err_cap, "Async MFT ProcessInput failed", hr);
            return -1;
        }
        nv12_ring_idx = (nv12_ring_idx + 1) % kNv12RingSize;

        if (!pending_outputs.empty()) {
            // Drain any extra need-input / have-output events without discarding already-queued output.
            if (FAILED(pump_async_events(err_buf, err_cap))) {
                return -1;
            }
            return pop_queued_output(out_buf, out_cap, out_len, out_is_keyframe);
        }

        auto out_start = std::chrono::steady_clock::now();
        auto out_deadline = out_start + std::chrono::milliseconds(5);
        while (true) {
            if (FAILED(pump_async_events(err_buf, err_cap))) {
                return -1;
            }
            if (!pending_outputs.empty()) {
                return pop_queued_output(out_buf, out_cap, out_len, out_is_keyframe);
            }
            auto elapsed = std::chrono::steady_clock::now() - out_start;
            if (pending_need_input > 0 && elapsed >= std::chrono::milliseconds(3)) {
                return 0;
            }
            if (std::chrono::steady_clock::now() >= out_deadline) {
                return 0;
            }
            std::this_thread::sleep_for(std::chrono::microseconds(150));
        }
    }
};

struct CursorOverlay {
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    ComPtr<ID3D11VertexShader> vs;
    ComPtr<ID3D11PixelShader> ps;
    ComPtr<ID3D11BlendState> blend;
    ComPtr<ID3D11RasterizerState> rast;
    ComPtr<ID3D11SamplerState> samp;
    ComPtr<ID3D11Buffer> cbuf;

    ComPtr<ID3D11Texture2D> cursor_tex;
    ComPtr<ID3D11ShaderResourceView> cursor_srv;
    uint32_t cursor_w = 0;
    uint32_t cursor_h = 0;

    ComPtr<ID3D11Texture2D> cached_rtv_tex;
    ComPtr<ID3D11RenderTargetView> cached_rtv;

    bool init(ID3D11Device* dev, ID3D11DeviceContext* ctx) {
        if (!dev || !ctx) return false;
        device = dev;
        context = ctx;

        HMODULE compiler_mod = LoadLibraryA("d3dcompiler_47.dll");
        if (!compiler_mod) {
            return false;
        }
        typedef HRESULT (WINAPI *PFN_D3DCompile)(
            LPCVOID, SIZE_T, LPCSTR, const D3D_SHADER_MACRO*, ID3DInclude*,
            LPCSTR, LPCSTR, UINT, UINT, ID3DBlob**, ID3DBlob**
        );
        auto p_d3d_compile = reinterpret_cast<PFN_D3DCompile>(
            GetProcAddress(compiler_mod, "D3DCompile")
        );
        if (!p_d3d_compile) {
            return false;
        }

        static const char* kVsSrc =
            "cbuffer CursorParams : register(b0) { float4 rect_ndc; };\n"
            "struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };\n"
            "VSOut main(uint vid : SV_VertexID) {\n"
            "  float2 c = float2((vid & 1u) ? 1.0 : 0.0, (vid & 2u) ? 1.0 : 0.0);\n"
            "  VSOut o;\n"
            "  o.pos = float4(rect_ndc.x + c.x * rect_ndc.z, rect_ndc.y + c.y * rect_ndc.w, 0.0, 1.0);\n"
            "  o.uv = c;\n"
            "  return o;\n"
            "}\n";

        static const char* kPsSrc =
            "Texture2D tex0 : register(t0);\n"
            "SamplerState samp0 : register(s0);\n"
            "float4 main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {\n"
            "  return tex0.Sample(samp0, uv);\n"
            "}\n";

        ComPtr<ID3DBlob> vs_blob;
        ComPtr<ID3DBlob> err_blob;
        HRESULT hr = p_d3d_compile(
            kVsSrc, std::strlen(kVsSrc), "cursor_vs", nullptr, nullptr,
            "main", "vs_4_0", 0, 0, &vs_blob, &err_blob
        );
        if (FAILED(hr) || !vs_blob) {
            return false;
        }
        hr = device->CreateVertexShader(vs_blob->GetBufferPointer(), vs_blob->GetBufferSize(), nullptr, &vs);
        if (FAILED(hr) || !vs) {
            return false;
        }

        ComPtr<ID3DBlob> ps_blob;
        err_blob.Reset();
        hr = p_d3d_compile(
            kPsSrc, std::strlen(kPsSrc), "cursor_ps", nullptr, nullptr,
            "main", "ps_4_0", 0, 0, &ps_blob, &err_blob
        );
        if (FAILED(hr) || !ps_blob) {
            return false;
        }
        hr = device->CreatePixelShader(ps_blob->GetBufferPointer(), ps_blob->GetBufferSize(), nullptr, &ps);
        if (FAILED(hr) || !ps) {
            return false;
        }

        D3D11_BLEND_DESC bdesc = {};
        bdesc.RenderTarget[0].BlendEnable = TRUE;
        bdesc.RenderTarget[0].SrcBlend = D3D11_BLEND_SRC_ALPHA;
        bdesc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
        bdesc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
        bdesc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
        bdesc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
        bdesc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
        bdesc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL;
        if (FAILED(device->CreateBlendState(&bdesc, &blend))) {
            return false;
        }

        D3D11_RASTERIZER_DESC rdesc = {};
        rdesc.FillMode = D3D11_FILL_SOLID;
        rdesc.CullMode = D3D11_CULL_NONE;
        rdesc.DepthClipEnable = FALSE;
        if (FAILED(device->CreateRasterizerState(&rdesc, &rast))) {
            return false;
        }

        D3D11_SAMPLER_DESC sdesc = {};
        sdesc.Filter = D3D11_FILTER_MIN_MAG_MIP_POINT;
        sdesc.AddressU = D3D11_TEXTURE_ADDRESS_CLAMP;
        sdesc.AddressV = D3D11_TEXTURE_ADDRESS_CLAMP;
        sdesc.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
        sdesc.MaxLOD = D3D11_FLOAT32_MAX;
        if (FAILED(device->CreateSamplerState(&sdesc, &samp))) {
            return false;
        }

        D3D11_BUFFER_DESC cdesc = {};
        cdesc.ByteWidth = 16;
        cdesc.Usage = D3D11_USAGE_DEFAULT;
        cdesc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
        if (FAILED(device->CreateBuffer(&cdesc, nullptr, &cbuf))) {
            return false;
        }

        return true;
    }

    bool update_shape(const uint8_t* bgra_data, uint32_t w, uint32_t h) {
        if (!bgra_data || w == 0 || h == 0 || w > 512 || h > 512) {
            return false;
        }
        if (!cursor_tex || cursor_w != w || cursor_h != h) {
            cursor_srv.Reset();
            cursor_tex.Reset();

            D3D11_TEXTURE2D_DESC td = {};
            td.Width = w;
            td.Height = h;
            td.MipLevels = 1;
            td.ArraySize = 1;
            td.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
            td.SampleDesc.Count = 1;
            td.Usage = D3D11_USAGE_DEFAULT;
            td.BindFlags = D3D11_BIND_SHADER_RESOURCE;

            D3D11_SUBRESOURCE_DATA init_data = {};
            init_data.pSysMem = bgra_data;
            init_data.SysMemPitch = w * 4;
            if (FAILED(device->CreateTexture2D(&td, &init_data, &cursor_tex)) || !cursor_tex) {
                return false;
            }
            if (FAILED(device->CreateShaderResourceView(cursor_tex.Get(), nullptr, &cursor_srv)) || !cursor_srv) {
                cursor_tex.Reset();
                return false;
            }
            cursor_w = w;
            cursor_h = h;
            return true;
        }

        context->UpdateSubresource(cursor_tex.Get(), 0, nullptr, bgra_data, w * 4, 0);
        return true;
    }

    bool draw(ID3D11Texture2D* target_tex, int32_t x, int32_t y) {
        if (!target_tex || !cursor_srv || cursor_w == 0 || cursor_h == 0) {
            return false;
        }

        D3D11_TEXTURE2D_DESC tdesc = {};
        target_tex->GetDesc(&tdesc);
        if (tdesc.Width < 2 || tdesc.Height < 2) {
            return false;
        }

        if (cached_rtv_tex.Get() != target_tex || !cached_rtv) {
            cached_rtv.Reset();
            cached_rtv_tex.Reset();
            if (FAILED(device->CreateRenderTargetView(target_tex, nullptr, &cached_rtv)) || !cached_rtv) {
                return false;
            }
            cached_rtv_tex = target_tex;
        }

        const float tw = static_cast<float>(tdesc.Width);
        const float th = static_cast<float>(tdesc.Height);
        const float rect_ndc[4] = {
            -1.0f + 2.0f * (static_cast<float>(x) / tw),
             1.0f - 2.0f * (static_cast<float>(y) / th),
             2.0f * (static_cast<float>(cursor_w) / tw),
            -2.0f * (static_cast<float>(cursor_h) / th),
        };
        context->UpdateSubresource(cbuf.Get(), 0, nullptr, rect_ndc, 0, 0);

        D3D11_VIEWPORT vp = {};
        vp.TopLeftX = 0.0f;
        vp.TopLeftY = 0.0f;
        vp.Width = tw;
        vp.Height = th;
        vp.MinDepth = 0.0f;
        vp.MaxDepth = 1.0f;

        ID3D11RenderTargetView* rtv_arr[1] = { cached_rtv.Get() };
        ID3D11ShaderResourceView* srv_arr[1] = { cursor_srv.Get() };
        ID3D11SamplerState* samp_arr[1] = { samp.Get() };
        ID3D11Buffer* cbuf_arr[1] = { cbuf.Get() };

        context->OMSetRenderTargets(1, rtv_arr, nullptr);
        const float blend_factor[4] = { 0.0f, 0.0f, 0.0f, 0.0f };
        context->OMSetBlendState(blend.Get(), blend_factor, 0xFFFFFFFFu);
        context->RSSetState(rast.Get());
        context->RSSetViewports(1, &vp);
        context->IASetInputLayout(nullptr);
        context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
        context->VSSetShader(vs.Get(), nullptr, 0);
        context->VSSetConstantBuffers(0, 1, cbuf_arr);
        context->PSSetShader(ps.Get(), nullptr, 0);
        context->PSSetShaderResources(0, 1, srv_arr);
        context->PSSetSamplers(0, 1, samp_arr);
        context->Draw(4, 0);

        ID3D11RenderTargetView* null_rtv[1] = { nullptr };
        ID3D11ShaderResourceView* null_srv[1] = { nullptr };
        context->OMSetRenderTargets(1, null_rtv, nullptr);
        context->PSSetShaderResources(0, 1, null_srv);
        return true;
    }
};

} // namespace

extern "C" {

void* mf_h264_create(
    void* d3d11_device_ptr,
    void* d3d11_context_ptr,
    uint32_t in_w,
    uint32_t in_h,
    const MfEncoderConfig* cfg,
    MfEncoderInfo* out_info,
    char* err_buf,
    uint32_t err_cap
) {
    if (!d3d11_device_ptr || !d3d11_context_ptr || !cfg) {
        write_err(err_buf, err_cap, "Invalid null pointer in mf_h264_create");
        return nullptr;
    }

    auto* enc = new MfH264Encoder();
    enc->device = reinterpret_cast<ID3D11Device*>(d3d11_device_ptr);
    enc->context = reinterpret_cast<ID3D11DeviceContext*>(d3d11_context_ptr);

    ComPtr<ID3D10Multithread> multithread;
    if (SUCCEEDED(enc->device.As(&multithread)) && multithread) {
        multithread->SetMultithreadProtected(TRUE);
    }

    HRESULT hr = enc->device.As(&enc->video_device);
    if (FAILED(hr) || !enc->video_device) {
        write_hr_err(err_buf, err_cap, "ID3D11VideoDevice unavailable on GPU", hr);
        delete enc;
        return nullptr;
    }
    hr = enc->context.As(&enc->video_context);
    if (FAILED(hr) || !enc->video_context) {
        write_hr_err(err_buf, err_cap, "ID3D11VideoContext unavailable on GPU", hr);
        delete enc;
        return nullptr;
    }

    enc->out_w = (cfg->out_width & ~1u);
    enc->out_h = (cfg->out_height & ~1u);
    if (enc->out_w < 16) enc->out_w = (in_w & ~1u);
    if (enc->out_h < 16) enc->out_h = (in_h & ~1u);
    enc->fps = std::max<uint32_t>(1, cfg->fps);
    enc->bitrate_bps = std::clamp<uint32_t>(cfg->bitrate_bps, 500000u, 50000000u);
    enc->low_latency_preset = cfg->low_latency_preset;
    enc->hw_only = cfg->hw_only;
    enc->crop_ultrawide_16_9 = cfg->crop_ultrawide_16_9;

    ComPtr<IDXGIDevice> dxgi_dev;
    if (SUCCEEDED(enc->device.As(&dxgi_dev)) && dxgi_dev) {
        ComPtr<IDXGIAdapter> ad;
        if (SUCCEEDED(dxgi_dev->GetAdapter(&ad)) && ad) {
            DXGI_ADAPTER_DESC ad_desc = {};
            if (SUCCEEDED(ad->GetDesc(&ad_desc))) {
                enc->device_vendor_id = ad_desc.VendorId;
            }
        }
    }

    hr = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
    if (FAILED(hr)) {
        write_hr_err(err_buf, err_cap, "MFStartup failed", hr);
        delete enc;
        return nullptr;
    }
    enc->mf_started = true;

    if (!enc->ensure_video_processor(in_w, in_h, err_buf, err_cap)) {
        delete enc;
        return nullptr;
    }
    if (!enc->init_encoder(err_buf, err_cap)) {
        delete enc;
        return nullptr;
    }

    if (out_info) {
        out_info->is_hardware = enc->is_hardware ? 1 : 0;
        std::snprintf(out_info->encoder_name, sizeof(out_info->encoder_name), "%s", enc->encoder_name.c_str());
    }

    return enc;
}

int32_t mf_h264_encode_d3d11(
    void* handle,
    void* src_bgra_tex_ptr,
    uint32_t src_w,
    uint32_t src_h,
    int64_t pts_100ns,
    uint8_t force_keyframe,
    uint8_t* out_buf,
    uint32_t out_cap,
    uint32_t* out_len,
    uint8_t* out_is_keyframe,
    char* err_buf,
    uint32_t err_cap
) {
    if (!handle || !src_bgra_tex_ptr) {
        write_err(err_buf, err_cap, "Null handle or texture in mf_h264_encode_d3d11");
        return -1;
    }
    auto* enc = static_cast<MfH264Encoder*>(handle);
    auto* tex = static_cast<ID3D11Texture2D*>(src_bgra_tex_ptr);
    return enc->encode_frame(tex, src_w, src_h, pts_100ns, force_keyframe, out_buf, out_cap, out_len, out_is_keyframe, err_buf, err_cap);
}

int32_t mf_h264_poll_output(
    void* handle,
    uint8_t* out_buf,
    uint32_t out_cap,
    uint32_t* out_len,
    uint8_t* out_is_keyframe,
    char* err_buf,
    uint32_t err_cap
) {
    if (!handle) {
        write_err(err_buf, err_cap, "Null handle in mf_h264_poll_output");
        return -1;
    }
    auto* enc = static_cast<MfH264Encoder*>(handle);
    return enc->poll_output(out_buf, out_cap, out_len, out_is_keyframe, err_buf, err_cap);
}

int32_t mf_h264_update_bitrate(void* handle, uint32_t bitrate_bps) {
    if (!handle) return -1;
    auto* enc = static_cast<MfH264Encoder*>(handle);
    enc->bitrate_bps = std::clamp<uint32_t>(bitrate_bps, 500000u, 50000000u);
    if (enc->codec_api) {
        const uint32_t max_bps = std::min<uint32_t>(50000000u, enc->bitrate_bps + enc->bitrate_bps / 5);
        const uint32_t vbv_bytes = std::clamp<uint32_t>(enc->bitrate_bps / 56u, 32768u, 750000u);
        set_codec_u32(enc->codec_api.Get(), CODECAPI_AVEncCommonMeanBitRate, enc->bitrate_bps);
        set_codec_u32(enc->codec_api.Get(), CODECAPI_AVEncCommonMaxBitRate, max_bps);
        set_codec_u32(enc->codec_api.Get(), CODECAPI_AVEncCommonBufferSize, vbv_bytes);
        return 0;
    }
    return -1;
}

void mf_h264_destroy(void* handle) {
    if (!handle) return;
    auto* enc = static_cast<MfH264Encoder*>(handle);
    delete enc;
}

void* mf_cursor_overlay_create(void* d3d11_device_ptr, void* d3d11_context_ptr) {
    if (!d3d11_device_ptr || !d3d11_context_ptr) return nullptr;
    auto* overlay = new CursorOverlay();
    if (!overlay->init(
            reinterpret_cast<ID3D11Device*>(d3d11_device_ptr),
            reinterpret_cast<ID3D11DeviceContext*>(d3d11_context_ptr)
        )) {
        delete overlay;
        return nullptr;
    }
    return overlay;
}

int32_t mf_cursor_overlay_update_shape(
    void* handle,
    const uint8_t* bgra_data,
    uint32_t width,
    uint32_t height
) {
    if (!handle) return -1;
    auto* overlay = static_cast<CursorOverlay*>(handle);
    return overlay->update_shape(bgra_data, width, height) ? 0 : -1;
}

int32_t mf_cursor_overlay_draw(
    void* handle,
    void* target_bgra_tex_ptr,
    int32_t x,
    int32_t y
) {
    if (!handle || !target_bgra_tex_ptr) return -1;
    auto* overlay = static_cast<CursorOverlay*>(handle);
    return overlay->draw(reinterpret_cast<ID3D11Texture2D*>(target_bgra_tex_ptr), x, y) ? 0 : -1;
}

void mf_cursor_overlay_destroy(void* handle) {
    if (!handle) return;
    auto* overlay = static_cast<CursorOverlay*>(handle);
    delete overlay;
}

} // extern "C"
