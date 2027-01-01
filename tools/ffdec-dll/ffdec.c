#define COBJMACROS
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d9.h>
#include <d3d11.h>
#include <dxva2api.h>

#include <limits.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavutil/error.h>
#include <libavutil/frame.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_d3d11va.h>
#include <libavutil/hwcontext_dxva2.h>
#include <libavutil/log.h>
#include <libavutil/pixfmt.h>

#include "ffdec_api.h"

static const GUID FFDEC_GUID_H264_VLD_NOFGT = {
    0x1b81be68, 0xa0c7, 0x11d3, {0xb9, 0x84, 0x00, 0xc0, 0x4f, 0x2e, 0x73, 0xc5}
};
static const GUID FFDEC_GUID_HEVC_VLD_MAIN = {
    0x5b11d51b, 0x2f4c, 0x4452, {0xbc, 0xc3, 0x09, 0xf2, 0xa1, 0x16, 0x0c, 0xc0}
};
static const GUID FFDEC_IID_DXVA2_DECODER_SERVICE = {
    0xfc51a551, 0xd5e7, 0x11d9, {0xaf, 0x55, 0x00, 0x05, 0x4e, 0x43, 0xff, 0x02}
};

struct FfDecHandle {
    AVCodecContext *ctx;
    AVBufferRef *hw_device_ctx;
    enum AVPixelFormat hw_pix_fmt;
    AVPacket *pkt;
    AVFrame *tmp_frame;
    AVFrame *out_frame;
    AVFrame *sw_frame;
    int32_t mode;
    int32_t active_backend;
};

static void set_err(char *err_buf, size_t err_cap, const char *fmt, ...) {
    if (!err_buf || err_cap == 0) {
        return;
    }
    va_list args;
    va_start(args, fmt);
    vsnprintf(err_buf, err_cap, fmt, args);
    va_end(args);
    err_buf[err_cap - 1] = '\0';
}

static void set_av_err(char *err_buf, size_t err_cap, const char *prefix, int errnum) {
    char av_msg[AV_ERROR_MAX_STRING_SIZE];
    av_msg[0] = '\0';
    av_strerror(errnum, av_msg, sizeof(av_msg));
    set_err(err_buf, err_cap, "%s: %s (%d)", prefix, av_msg, errnum);
}

static const GUID *profile_guid_for_codec(int32_t codec) {
    if (codec == FFDEC_CODEC_H264) {
        return &FFDEC_GUID_H264_VLD_NOFGT;
    }
    if (codec == FFDEC_CODEC_H265) {
        return &FFDEC_GUID_HEVC_VLD_MAIN;
    }
    return NULL;
}

static enum AVCodecID codec_id_for(int32_t codec) {
    if (codec == FFDEC_CODEC_H264) {
        return AV_CODEC_ID_H264;
    }
    if (codec == FFDEC_CODEC_H265) {
        return AV_CODEC_ID_HEVC;
    }
    return AV_CODEC_ID_NONE;
}

static int32_t d3d11va_supports_profile(AVBufferRef *device_ctx, const GUID *target) {
    if (!device_ctx || !device_ctx->data || !target) {
        return 0;
    }
    AVHWDeviceContext *hw = (AVHWDeviceContext *)device_ctx->data;
    AVD3D11VADeviceContext *d3d11 = (AVD3D11VADeviceContext *)hw->hwctx;
    if (!d3d11 || !d3d11->video_device) {
        return 0;
    }
    ID3D11VideoDevice *vdev = d3d11->video_device;
    UINT count = ID3D11VideoDevice_GetVideoDecoderProfileCount(vdev);
    for (UINT i = 0; i < count; i++) {
        GUID guid;
        if (SUCCEEDED(ID3D11VideoDevice_GetVideoDecoderProfile(vdev, i, &guid))) {
            if (IsEqualGUID(&guid, target)) {
                return 1;
            }
        }
    }
    return 0;
}

static int32_t dxva2_supports_profile(AVBufferRef *device_ctx, const GUID *target) {
    if (!device_ctx || !device_ctx->data || !target) {
        return 0;
    }
    AVHWDeviceContext *hw = (AVHWDeviceContext *)device_ctx->data;
    AVDXVA2DeviceContext *dxva2 = (AVDXVA2DeviceContext *)hw->hwctx;
    if (!dxva2 || !dxva2->devmgr) {
        return 0;
    }
    HANDLE dev_handle = NULL;
    HRESULT hr = IDirect3DDeviceManager9_OpenDeviceHandle(dxva2->devmgr, &dev_handle);
    if (FAILED(hr) || !dev_handle) {
        return 0;
    }
    IDirectXVideoDecoderService *svc = NULL;
    hr = IDirect3DDeviceManager9_GetVideoService(
        dxva2->devmgr, dev_handle, &FFDEC_IID_DXVA2_DECODER_SERVICE, (void **)&svc);
    int32_t found = 0;
    if (SUCCEEDED(hr) && svc) {
        UINT count = 0;
        GUID *guids = NULL;
        if (SUCCEEDED(IDirectXVideoDecoderService_GetDecoderDeviceGuids(svc, &count, &guids)) && guids) {
            for (UINT i = 0; i < count; i++) {
                if (IsEqualGUID(&guids[i], target)) {
                    found = 1;
                    break;
                }
            }
            CoTaskMemFree(guids);
        }
        IDirectXVideoDecoderService_Release(svc);
    }
    IDirect3DDeviceManager9_CloseDeviceHandle(dxva2->devmgr, dev_handle);
    return found;
}

static int try_create_hw_device(
    int32_t codec,
    int32_t backend_kind,
    AVBufferRef **out_ctx,
    enum AVPixelFormat *out_pix_fmt) {
    const GUID *target = profile_guid_for_codec(codec);
    if (!target) {
        return 0;
    }
    enum AVHWDeviceType dev_type =
        (backend_kind == FFDEC_BACKEND_D3D11VA) ? AV_HWDEVICE_TYPE_D3D11VA : AV_HWDEVICE_TYPE_DXVA2;
    enum AVPixelFormat pix_fmt =
        (backend_kind == FFDEC_BACKEND_D3D11VA) ? AV_PIX_FMT_D3D11 : AV_PIX_FMT_DXVA2_VLD;

    AVBufferRef *dev_ctx = NULL;
    if (av_hwdevice_ctx_create(&dev_ctx, dev_type, NULL, NULL, 0) < 0 || !dev_ctx) {
        return 0;
    }
    int32_t ok = (backend_kind == FFDEC_BACKEND_D3D11VA)
        ? d3d11va_supports_profile(dev_ctx, target)
        : dxva2_supports_profile(dev_ctx, target);
    if (!ok) {
        av_buffer_unref(&dev_ctx);
        return 0;
    }
    *out_ctx = dev_ctx;
    *out_pix_fmt = pix_fmt;
    return 1;
}

static enum AVPixelFormat ffdec_get_format(AVCodecContext *ctx, const enum AVPixelFormat *pix_fmts) {
    FfDecHandle *h = (FfDecHandle *)ctx->opaque;
    if (h && h->hw_pix_fmt != AV_PIX_FMT_NONE) {
        for (const enum AVPixelFormat *p = pix_fmts; *p != AV_PIX_FMT_NONE; p++) {
            if (*p == h->hw_pix_fmt) {
                return *p;
            }
        }
        if (h->mode == FFDEC_MODE_HW_ONLY) {
            return AV_PIX_FMT_NONE;
        }
    }
    enum AVPixelFormat fallback = AV_PIX_FMT_NONE;
    for (const enum AVPixelFormat *p = pix_fmts; *p != AV_PIX_FMT_NONE; p++) {
        if (*p == AV_PIX_FMT_NV12 || *p == AV_PIX_FMT_YUV420P || *p == AV_PIX_FMT_YUVJ420P) {
            fallback = *p;
            break;
        }
    }
    if (h && fallback != AV_PIX_FMT_NONE) {
        h->active_backend = FFDEC_BACKEND_SW;
    }
    return fallback;
}

static int32_t sw_thread_count(void) {
    SYSTEM_INFO si;
    GetSystemInfo(&si);
    return (si.dwNumberOfProcessors <= 1) ? 1 : 2;
}

static int open_decoder_instance(
    FfDecHandle *h,
    const AVCodec *decoder,
    int32_t backend_kind,
    AVBufferRef *hw_ctx,
    enum AVPixelFormat hw_pix_fmt,
    char *err_buf,
    size_t err_cap) {
    AVCodecContext *ctx = avcodec_alloc_context3(decoder);
    if (!ctx) {
        set_err(err_buf, err_cap, "avcodec_alloc_context3 failed");
        return FFDEC_ERR_GENERIC;
    }
    ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    ctx->flags2 |= AV_CODEC_FLAG2_FAST;

    if (backend_kind != FFDEC_BACKEND_SW && hw_ctx) {
        h->hw_device_ctx = hw_ctx;
        h->hw_pix_fmt = hw_pix_fmt;
        h->active_backend = backend_kind;
        ctx->hw_device_ctx = av_buffer_ref(hw_ctx);
        ctx->thread_count = 1;
        ctx->opaque = h;
        ctx->get_format = ffdec_get_format;
    } else {
        h->hw_device_ctx = NULL;
        h->hw_pix_fmt = AV_PIX_FMT_NONE;
        h->active_backend = FFDEC_BACKEND_SW;
        ctx->thread_type = FF_THREAD_SLICE;
        ctx->thread_count = sw_thread_count();
    }

    int ret = avcodec_open2(ctx, decoder, NULL);
    if (ret < 0) {
        avcodec_free_context(&ctx);
        if (backend_kind != FFDEC_BACKEND_SW) {
            av_buffer_unref(&h->hw_device_ctx);
            h->hw_pix_fmt = AV_PIX_FMT_NONE;
            set_av_err(err_buf, err_cap, "avcodec_open2 (hw) failed", ret);
            return FFDEC_ERR_HW_UNAVAILABLE;
        }
        set_av_err(err_buf, err_cap, "avcodec_open2 (sw) failed", ret);
        return FFDEC_ERR_GENERIC;
    }
    h->ctx = ctx;
    return 0;
}

uint32_t ffdec_abi_version(void) {
    return FFDEC_ABI_VERSION;
}

int32_t ffdec_probe_hw(int32_t codec, int32_t *out_backend) {
    av_log_set_level(AV_LOG_ERROR);
    if (out_backend) {
        *out_backend = FFDEC_BACKEND_SW;
    }
    enum AVCodecID cid = codec_id_for(codec);
    if (cid == AV_CODEC_ID_NONE || !avcodec_find_decoder(cid)) {
        return 0;
    }
    const int32_t order[2] = {FFDEC_BACKEND_D3D11VA, FFDEC_BACKEND_DXVA2};
    for (int i = 0; i < 2; i++) {
        AVBufferRef *dev_ctx = NULL;
        enum AVPixelFormat pix_fmt = AV_PIX_FMT_NONE;
        if (try_create_hw_device(codec, order[i], &dev_ctx, &pix_fmt)) {
            av_buffer_unref(&dev_ctx);
            if (out_backend) {
                *out_backend = order[i];
            }
            return 1;
        }
    }
    return 0;
}

int32_t ffdec_create(
    int32_t codec,
    int32_t mode,
    FfDecHandle **out_handle,
    int32_t *out_backend,
    char *err_buf,
    size_t err_cap) {
    av_log_set_level(AV_LOG_ERROR);
    if (!out_handle) {
        set_err(err_buf, err_cap, "out_handle is null");
        return FFDEC_ERR_GENERIC;
    }
    *out_handle = NULL;
    if (out_backend) {
        *out_backend = FFDEC_BACKEND_SW;
    }

    enum AVCodecID cid = codec_id_for(codec);
    if (cid == AV_CODEC_ID_NONE) {
        set_err(err_buf, err_cap, "unsupported codec id: %d", codec);
        return FFDEC_ERR_GENERIC;
    }
    const AVCodec *decoder = avcodec_find_decoder(cid);
    if (!decoder) {
        set_err(err_buf, err_cap, "FFmpeg decoder not found for codec %d", codec);
        return FFDEC_ERR_GENERIC;
    }

    FfDecHandle *h = (FfDecHandle *)calloc(1, sizeof(FfDecHandle));
    if (!h) {
        set_err(err_buf, err_cap, "out of memory allocating FfDecHandle");
        return FFDEC_ERR_GENERIC;
    }
    h->hw_pix_fmt = AV_PIX_FMT_NONE;
    h->mode = mode;
    h->pkt = av_packet_alloc();
    h->tmp_frame = av_frame_alloc();
    h->out_frame = av_frame_alloc();
    h->sw_frame = av_frame_alloc();
    if (!h->pkt || !h->tmp_frame || !h->out_frame || !h->sw_frame) {
        set_err(err_buf, err_cap, "failed to allocate FFmpeg packet/frame");
        ffdec_destroy(h);
        return FFDEC_ERR_GENERIC;
    }

    int opened = 0;
    if (mode != FFDEC_MODE_SW_ONLY) {
        const int32_t order[2] = {FFDEC_BACKEND_D3D11VA, FFDEC_BACKEND_DXVA2};
        for (int i = 0; i < 2; i++) {
            AVBufferRef *dev_ctx = NULL;
            enum AVPixelFormat pix_fmt = AV_PIX_FMT_NONE;
            if (!try_create_hw_device(codec, order[i], &dev_ctx, &pix_fmt)) {
                continue;
            }
            int rc = open_decoder_instance(h, decoder, order[i], dev_ctx, pix_fmt, err_buf, err_cap);
            if (rc == 0) {
                opened = 1;
                break;
            }
            /* `open_decoder_instance` unrefs `h->hw_device_ctx` on failure. */
        }
        if (!opened && mode == FFDEC_MODE_HW_ONLY) {
            set_err(err_buf, err_cap, "no D3D11VA or DXVA2 hardware decoder available for codec %d", codec);
            ffdec_destroy(h);
            return FFDEC_ERR_HW_UNAVAILABLE;
        }
    }

    if (!opened) {
        int rc = open_decoder_instance(h, decoder, FFDEC_BACKEND_SW, NULL, AV_PIX_FMT_NONE, err_buf, err_cap);
        if (rc != 0) {
            ffdec_destroy(h);
            return rc;
        }
    }

    *out_handle = h;
    if (out_backend) {
        *out_backend = h->active_backend;
    }
    return 0;
}

int32_t ffdec_decode(
    FfDecHandle *handle,
    const uint8_t *data,
    size_t len,
    FfDecFrame *out_frame,
    char *err_buf,
    size_t err_cap) {
    if (!handle || !handle->ctx || !out_frame) {
        set_err(err_buf, err_cap, "invalid arguments to ffdec_decode");
        return FFDEC_ERR_GENERIC;
    }
    memset(out_frame, 0, sizeof(*out_frame));
    if (!data || len == 0) {
        return 0;
    }
    if (len > (size_t)INT_MAX - AV_INPUT_BUFFER_PADDING_SIZE) {
        set_err(err_buf, err_cap, "input packet too large: %zu", len);
        return FFDEC_ERR_GENERIC;
    }

    av_packet_unref(handle->pkt);
    int ret = av_new_packet(handle->pkt, (int)len);
    if (ret < 0) {
        set_av_err(err_buf, err_cap, "av_new_packet failed", ret);
        return FFDEC_ERR_GENERIC;
    }
    memcpy(handle->pkt->data, data, len);

    ret = avcodec_send_packet(handle->ctx, handle->pkt);
    av_packet_unref(handle->pkt);
    if (ret < 0 && ret != AVERROR(EAGAIN)) {
        if (ret == AVERROR_EOF) {
            return 0;
        }
        set_av_err(err_buf, err_cap, "avcodec_send_packet failed", ret);
        return FFDEC_ERR_GENERIC;
    }

    int got_frame = 0;
    av_frame_unref(handle->out_frame);
    for (;;) {
        av_frame_unref(handle->tmp_frame);
        ret = avcodec_receive_frame(handle->ctx, handle->tmp_frame);
        if (ret == AVERROR(EAGAIN) || ret == AVERROR_EOF) {
            break;
        }
        if (ret < 0) {
            set_av_err(err_buf, err_cap, "avcodec_receive_frame failed", ret);
            return FFDEC_ERR_GENERIC;
        }
        av_frame_unref(handle->out_frame);
        av_frame_move_ref(handle->out_frame, handle->tmp_frame);
        got_frame = 1;
    }

    if (!got_frame) {
        return 0;
    }

    AVFrame *view = handle->out_frame;
    if (view->format == AV_PIX_FMT_D3D11 || view->format == AV_PIX_FMT_DXVA2_VLD) {
        av_frame_unref(handle->sw_frame);
        handle->sw_frame->format = AV_PIX_FMT_NV12;
        ret = av_hwframe_transfer_data(handle->sw_frame, view, 0);
        if (ret < 0) {
            set_av_err(err_buf, err_cap, "av_hwframe_transfer_data failed", ret);
            return FFDEC_ERR_GENERIC;
        }
        handle->sw_frame->color_range = view->color_range;
        view = handle->sw_frame;
    }

    if (view->width <= 0 || view->height <= 0) {
        return 0;
    }

    out_frame->width = (uint32_t)view->width;
    out_frame->height = (uint32_t)view->height;
    out_frame->backend = handle->active_backend;
    out_frame->full_range = (view->color_range == AVCOL_RANGE_JPEG || view->format == AV_PIX_FMT_YUVJ420P) ? 1 : 0;

    if (view->format == AV_PIX_FMT_NV12) {
        out_frame->pix_fmt = FFDEC_PIX_NV12;
        out_frame->planes[0] = view->data[0];
        out_frame->planes[1] = view->data[1];
        out_frame->linesize[0] = view->linesize[0];
        out_frame->linesize[1] = view->linesize[1];
        return 1;
    }
    if (view->format == AV_PIX_FMT_YUV420P || view->format == AV_PIX_FMT_YUVJ420P) {
        out_frame->pix_fmt = FFDEC_PIX_YUV420P;
        out_frame->planes[0] = view->data[0];
        out_frame->planes[1] = view->data[1];
        out_frame->planes[2] = view->data[2];
        out_frame->linesize[0] = view->linesize[0];
        out_frame->linesize[1] = view->linesize[1];
        out_frame->linesize[2] = view->linesize[2];
        return 1;
    }

    set_err(err_buf, err_cap, "unsupported decoded pixel format: %d", view->format);
    return FFDEC_ERR_GENERIC;
}

void ffdec_flush(FfDecHandle *handle) {
    if (handle && handle->ctx) {
        avcodec_flush_buffers(handle->ctx);
    }
}

void ffdec_destroy(FfDecHandle *handle) {
    if (!handle) {
        return;
    }
    if (handle->ctx) {
        avcodec_free_context(&handle->ctx);
    }
    if (handle->hw_device_ctx) {
        av_buffer_unref(&handle->hw_device_ctx);
    }
    if (handle->sw_frame) {
        av_frame_free(&handle->sw_frame);
    }
    if (handle->out_frame) {
        av_frame_free(&handle->out_frame);
    }
    if (handle->tmp_frame) {
        av_frame_free(&handle->tmp_frame);
    }
    if (handle->pkt) {
        av_packet_free(&handle->pkt);
    }
    free(handle);
}
