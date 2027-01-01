#ifndef RELAYDESK_FFDEC_API_H
#define RELAYDESK_FFDEC_API_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define FFDEC_ABI_VERSION 1

#define FFDEC_CODEC_H264 0
#define FFDEC_CODEC_H265 1

#define FFDEC_MODE_AUTO 0
#define FFDEC_MODE_HW_ONLY 1
#define FFDEC_MODE_SW_ONLY 2

#define FFDEC_BACKEND_SW 0
#define FFDEC_BACKEND_D3D11VA 1
#define FFDEC_BACKEND_DXVA2 2

#define FFDEC_PIX_NV12 0
#define FFDEC_PIX_YUV420P 1

#define FFDEC_ERR_GENERIC -1
#define FFDEC_ERR_HW_UNAVAILABLE -2

typedef struct FfDecHandle FfDecHandle;

typedef struct FfDecFrame {
    uint32_t width;
    uint32_t height;
    int32_t pix_fmt;
    int32_t backend;
    int32_t full_range;
    const uint8_t *planes[3];
    int32_t linesize[3];
} FfDecFrame;

uint32_t ffdec_abi_version(void);
int32_t ffdec_probe_hw(int32_t codec, int32_t *out_backend);
int32_t ffdec_create(
    int32_t codec,
    int32_t mode,
    FfDecHandle **out_handle,
    int32_t *out_backend,
    char *err_buf,
    size_t err_cap);
int32_t ffdec_decode(
    FfDecHandle *handle,
    const uint8_t *data,
    size_t len,
    FfDecFrame *out_frame,
    char *err_buf,
    size_t err_cap);
void ffdec_flush(FfDecHandle *handle);
void ffdec_destroy(FfDecHandle *handle);

#ifdef __cplusplus
}
#endif

#endif /* RELAYDESK_FFDEC_API_H */
