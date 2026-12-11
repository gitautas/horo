// Phase 0 spike for docs/ffmpeg-video-plan.md: encode a moving test card
// with one FFmpeg H.264 encoder, check what a call needs from it (one packet
// per frame, IDR + SPS/PPS on every requested keyframe, no filler), decode it
// back (software, or a hardware decoder) and report PSNR and timings.
//
//   h264probe ENCODER WxH [frames] [k=v,k=v]   e.g. h264probe h264_vaapi 1280x720
//   env: HWDEC=vaapi|cuda|vulkan|videotoolbox  decode on hardware as well
//        DEVICE=/dev/dri/renderD129            device for VA-API / Vulkan
//        DUMP=out.h264                         write the Annex B stream
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/imgutils.h>
#include <libavutil/opt.h>
#include <libavutil/pixdesc.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#define DIE(...) do { fprintf(stderr, "FAIL: " __VA_ARGS__); fprintf(stderr, "\n"); exit(1); } while (0)
static char errbuf[128];
static const char *err(int e) { av_strerror(e, errbuf, sizeof errbuf); return errbuf; }
static double now_ms(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1e3 + t.tv_nsec / 1e6; }
static int cmpd(const void *a, const void *b) { double x = *(double *)a, y = *(double *)b; return x < y ? -1 : x > y; }
static double pct(double *v, int n, double p) { if (!n) return 0; qsort(v, n, sizeof *v, cmpd); return v[(int)((n - 1) * p)]; }

// Limited-range NV12 test card: moving gradient, a bouncing box, a ticking bar.
static void card(uint8_t *y, int ys, uint8_t *uv, int uvs, int w, int h, int i) {
    for (int r = 0; r < h; r++)
        for (int c = 0; c < w; c++)
            y[r * ys + c] = 16 + ((c + r / 2 + i * 4) % 220);
    int bx = (i * 7) % (w > 64 ? w - 64 : 1), by = (i * 5) % (h > 64 ? h - 64 : 1);
    for (int r = by; r < by + 64 && r < h; r++)
        for (int c = bx; c < bx + 64 && c < w; c++) y[r * ys + c] = 235;
    for (int r = 0; r < h / 2; r++)
        for (int c = 0; c < w / 2; c++) {
            uv[r * uvs + 2 * c] = 128 + (int)(60 * sin((c + i) * 0.05));
            uv[r * uvs + 2 * c + 1] = 128 + (int)(60 * cos((r + i) * 0.04));
        }
    for (int r = h - 16; r < h; r++)
        for (int c = 0; c < (i * 8) % w; c++) y[r * ys + c] = 200;
}

static double psnr_y(const AVFrame *f, int w, int h, int i) {
    uint8_t *ref = malloc((size_t)w * h), *uv = malloc((size_t)w * h);
    card(ref, w, uv, w, w, h, i);
    double se = 0;
    for (int r = 0; r < h; r++)
        for (int c = 0; c < w; c++) { int d = ref[r * w + c] - f->data[0][r * f->linesize[0] + c]; se += d * d; }
    free(ref); free(uv);
    double mse = se / ((double)w * h);
    return mse == 0 ? 99 : 10 * log10(255.0 * 255.0 / mse);
}

// NAL types present in an Annex B packet, as a bitmask; strips 9 and 12 in place.
static int nals(AVPacket *p, int *stripped) {
    int mask = 0; uint8_t *d = p->data; int n = p->size, o = 0, start = -1, out = 0;
    uint8_t *buf = malloc(n + 4);
    for (int i = 0; i + 3 <= n; ) {
        int sc = (d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1) ? 3 : (i + 4 <= n && !d[i] && !d[i + 1] && !d[i + 2] && d[i + 3] == 1) ? 4 : 0;
        if (sc) {
            if (start >= 0) { int t = d[start] & 31; mask |= 1 << t; if (t == 9 || t == 12) *stripped += i - o; else { memcpy(buf + out, d + o, i - o); out += i - o; } }
            o = i; i += sc; start = i;
        } else i++;
    }
    if (start >= 0) { int t = d[start] & 31; mask |= 1 << t; if (t == 9 || t == 12) *stripped += n - o; else { memcpy(buf + out, d + o, n - o); out += n - o; } }
    memcpy(p->data, buf, out); p->size = out; free(buf);
    return mask;
}

typedef struct { uint8_t *data; int size; int64_t pts; } Pkt;

int main(int argc, char **argv) {
    if (argc < 3) DIE("usage: %s ENCODER WxH [frames] [k=v,...]", argv[0]);
    const char *name = argv[1]; int w, h, n = argc > 3 ? atoi(argv[3]) : 150;
    if (sscanf(argv[2], "%dx%d", &w, &h) != 2) DIE("size");
    const char *dev = getenv("DEVICE");
    av_log_set_level(getenv("VERBOSE") ? AV_LOG_VERBOSE : AV_LOG_ERROR);

    const AVCodec *codec = avcodec_find_encoder_by_name(name);
    if (!codec) DIE("no encoder %s in this build", name);
    AVCodecContext *enc = avcodec_alloc_context3(codec);
    int fps = 30, kbps = w * h >= 1280 * 720 ? (w * h >= 1920 * 1080 ? 3000 : 1700) : (w * h >= 640 * 360 ? 600 : 200);
    enc->width = w; enc->height = h;
    enc->time_base = (AVRational){1, 90000}; enc->framerate = (AVRational){fps, 1};
    enc->gop_size = 3 * fps; enc->max_b_frames = 0; enc->refs = 1; enc->thread_count = 1;
    enc->bit_rate = enc->rc_max_rate = kbps * 1000LL; enc->rc_buffer_size = kbps * 1000;
    enc->profile = AV_PROFILE_H264_CONSTRAINED_BASELINE;
    enc->colorspace = AVCOL_SPC_SMPTE170M; enc->color_range = AVCOL_RANGE_MPEG;
    enc->color_primaries = AVCOL_PRI_SMPTE170M; enc->color_trc = AVCOL_TRC_SMPTE170M;
    enc->flags |= AV_CODEC_FLAG_LOW_DELAY;

    // Software NV12 input if the encoder takes it, else a hardware frames context.
    AVBufferRef *hwdev = NULL; int sw_in = 0;
    const enum AVPixelFormat *fmts = NULL; int nfmts = 0;
    avcodec_get_supported_config(NULL, codec, AV_CODEC_CONFIG_PIX_FORMAT, 0, (const void **)&fmts, &nfmts);
    for (int i = 0; i < nfmts; i++) if (fmts[i] == AV_PIX_FMT_NV12) sw_in = 1; else if (fmts[i] == AV_PIX_FMT_YUV420P && !sw_in) sw_in = 2;
    if (sw_in) enc->pix_fmt = sw_in == 1 ? AV_PIX_FMT_NV12 : AV_PIX_FMT_YUV420P;
    else {
        const AVCodecHWConfig *cfg = NULL;
        for (int i = 0; (cfg = avcodec_get_hw_config(codec, i)); i++) if (cfg->methods & AV_CODEC_HW_CONFIG_METHOD_HW_FRAMES_CTX) break;
        if (!cfg) DIE("%s takes neither NV12 nor hw frames", name);
        int e = av_hwdevice_ctx_create(&hwdev, cfg->device_type, dev, NULL, 0);
        if (e < 0) DIE("open %s device: %s", av_hwdevice_get_type_name(cfg->device_type), err(e));
        AVBufferRef *fr = av_hwframe_ctx_alloc(hwdev);
        AVHWFramesContext *fc = (AVHWFramesContext *)fr->data;
        fc->format = cfg->pix_fmt; fc->sw_format = AV_PIX_FMT_NV12; fc->width = w; fc->height = h; fc->initial_pool_size = 4;
        if ((e = av_hwframe_ctx_init(fr)) < 0) DIE("hw frames %dx%d: %s", w, h, err(e));
        enc->pix_fmt = cfg->pix_fmt; enc->hw_frames_ctx = fr;
    }
    AVDictionary *opts = NULL;
    if (argc > 4 && *argv[4]) av_dict_parse_string(&opts, argv[4], "=", ",", 0);
    double t0 = now_ms();
    int e = avcodec_open2(enc, codec, &opts);
    double open_ms = now_ms() - t0;
    AVDictionaryEntry *left = NULL;
    while ((left = av_dict_get(opts, "", left, AV_DICT_IGNORE_SUFFIX))) printf("  WARN option not taken: %s=%s\n", left->key, left->value);
    if (e < 0) DIE("open %s %dx%d: %s", name, w, h, err(e));

    AVFrame *sw = av_frame_alloc(); sw->format = AV_PIX_FMT_NV12;
    AVFrame *i420 = av_frame_alloc(); i420->format = AV_PIX_FMT_YUV420P; i420->width = w; i420->height = h; av_frame_get_buffer(i420, 0); sw->width = w; sw->height = h; av_frame_get_buffer(sw, 0);
    AVPacket *pkt = av_packet_alloc();
    Pkt *out = calloc(n + 8, sizeof *out); int npk = 0;
    double *et = calloc(n, sizeof *et);
    int late = 0, multi = 0, missing_key = 0, extra_idr = 0, keys = 0, filler = 0, aud = 0, sei = 0, stripped = 0;
    long bytes = 0;
    for (int i = 0; i < n; i++) {
        int want_key = i == 0 || i % 37 == 0;
        av_frame_make_writable(sw);
        card(sw->data[0], sw->linesize[0], sw->data[1], sw->linesize[1], w, h, i);
        t0 = now_ms();
        AVFrame *in = sw;
        if (sw_in == 2) {
            av_frame_make_writable(i420);
            for (int r = 0; r < h; r++) memcpy(i420->data[0] + r * i420->linesize[0], sw->data[0] + r * sw->linesize[0], w);
            for (int r = 0; r < h / 2; r++) for (int c = 0; c < w / 2; c++) {
                i420->data[1][r * i420->linesize[1] + c] = sw->data[1][r * sw->linesize[1] + 2 * c];
                i420->data[2][r * i420->linesize[2] + c] = sw->data[1][r * sw->linesize[1] + 2 * c + 1];
            }
            in = i420;
        }
        if (!sw_in) {
            in = av_frame_alloc();
            if ((e = av_hwframe_get_buffer(enc->hw_frames_ctx, in, 0)) < 0) DIE("hw buffer: %s", err(e));
            if ((e = av_hwframe_transfer_data(in, sw, 0)) < 0) DIE("upload: %s", err(e));
        }
        in->pts = i * (90000 / fps);
        in->pict_type = want_key ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
        if (want_key) in->flags |= AV_FRAME_FLAG_KEY; else in->flags &= ~AV_FRAME_FLAG_KEY;
        if ((e = avcodec_send_frame(enc, in)) < 0) DIE("send frame %d: %s", i, err(e));
        int got = 0;
        while ((e = avcodec_receive_packet(enc, pkt)) == 0) {
            got++;
            if (pkt->pts != in->pts) late++;
            int m = nals(pkt, &stripped);
            if (m & (1 << 12)) filler++;
            if (m & (1 << 9)) aud++;
            if (m & (1 << 6)) sei++;
            int idr = m & (1 << 5), ps = (m & (1 << 7)) && (m & (1 << 8));
            if (idr) keys++;
            if (pkt->pts == in->pts && want_key && !(idr && ps)) missing_key++;
            if (idr && !want_key) extra_idr++;
            if (idr && !ps) missing_key++;
            out[npk].data = av_memdup(pkt->data, pkt->size); out[npk].size = pkt->size; out[npk].pts = pkt->pts; npk++;
            bytes += pkt->size;
            av_packet_unref(pkt);
        }
        if (e != AVERROR(EAGAIN)) DIE("receive %d: %s", i, err(e));
        et[i] = now_ms() - t0;
        if (got != 1) multi++;
        if (!sw_in) av_frame_free(&in);
    }
    avcodec_send_frame(enc, NULL);
    int flushed = 0;
    while (avcodec_receive_packet(enc, pkt) == 0) { flushed++; av_packet_unref(pkt); }
    double kbps_out = bytes * 8.0 / (n / (double)fps) / 1000;
    printf("ENC %-18s %4dx%-4d frames=%d open=%.0fms enc_p50=%.2fms enc_p95=%.2fms target=%dkbps got=%.0fkbps "
           "frames_without_exactly_one_packet=%d late=%d flushed=%d idr=%d missing_key_or_ps=%d unrequested_idr=%d "
           "filler_pkts=%d aud_pkts=%d sei_pkts=%d stripped_bytes=%d extradata=%d\n",
           name, w, h, n, open_ms, pct(et, n, .5), pct(et, n, .95), kbps, kbps_out, multi, late, flushed, keys,
           missing_key, extra_idr, filler, aud, sei, stripped, enc->extradata_size);
    if (getenv("DUMP")) { FILE *f = fopen(getenv("DUMP"), "wb"); for (int i = 0; i < npk; i++) fwrite(out[i].data, 1, out[i].size, f); fclose(f); }

    // Decode back: software always, plus HWDEC if asked.
    for (int pass = 0; pass < (getenv("HWDEC") ? 2 : 1); pass++) {
        const AVCodec *dc = avcodec_find_decoder(AV_CODEC_ID_H264);
        AVCodecContext *dec = avcodec_alloc_context3(dc);
        dec->flags |= AV_CODEC_FLAG_LOW_DELAY; dec->flags2 |= AV_CODEC_FLAG2_FAST;
        dec->thread_type = FF_THREAD_SLICE; dec->thread_count = 2;
        AVBufferRef *dd = NULL; const char *label = "sw";
        if (pass == 1) {
            label = getenv("HWDEC");
            enum AVHWDeviceType t = av_hwdevice_find_type_by_name(label);
            if ((e = av_hwdevice_ctx_create(&dd, t, dev, NULL, 0)) < 0) { printf("DEC %s: no device: %s\n", label, err(e)); break; }
            dec->hw_device_ctx = av_buffer_ref(dd);
        }
        if ((e = avcodec_open2(dec, dc, NULL)) < 0) DIE("open decoder: %s", err(e));
        AVFrame *f = av_frame_alloc(), *dl = av_frame_alloc();
        double *dt = calloc(npk, sizeof *dt), psnr_min = 99, psnr_sum = 0; int nf = 0, lag = 0, hwfr = 0;
        for (int i = 0; i < npk; i++) {
            pkt->data = out[i].data; pkt->size = out[i].size; pkt->pts = out[i].pts;
            t0 = now_ms();
            if ((e = avcodec_send_packet(dec, pkt)) < 0) DIE("decode send %d: %s", i, err(e));
            int got = 0;
            while (avcodec_receive_frame(dec, f) == 0) {
                AVFrame *s = f;
                if (f->hw_frames_ctx) { hwfr++; av_hwframe_transfer_data(dl, f, 0); dl->pts = f->pts; s = dl; }
                if (!got) dt[i] = now_ms() - t0;
                int idx = (int)(s->pts / (90000 / fps));
                double p = psnr_y(s, w, h, idx); psnr_sum += p; if (p < psnr_min) psnr_min = p;
                if (s->pts != out[i].pts) lag++;
                nf++; got++;
                av_frame_unref(f); av_frame_unref(dl);
            }
            if (!got) lag++;
        }
        printf("DEC %-6s %4dx%-4d frames=%d/%d hw_frames=%d lagging=%d dec_p50=%.2fms dec_p95=%.2fms psnr_y_avg=%.1f psnr_y_min=%.1f\n",
               label, w, h, nf, npk, hwfr, lag, pct(dt, npk, .5), pct(dt, npk, .95), nf ? psnr_sum / nf : 0, psnr_min);
        avcodec_free_context(&dec); av_buffer_unref(&dd);
    }
    return 0;
}
