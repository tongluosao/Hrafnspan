package com.hrafnspan.mobile;

import android.content.Context;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Paint;
import android.view.SurfaceView;
import android.view.View;

/** Draws the host cursor over MediaCodec's separate video surface. */
final class RemoteCursorView extends View {
    private final SurfaceView video;
    private final Paint paint = new Paint(Paint.FILTER_BITMAP_FLAG);
    private Bitmap shape;
    private long session;
    private int shapeId, x, y, hotX, hotY, videoWidth, videoHeight;
    private boolean visible;

    RemoteCursorView(Context context, SurfaceView video) {
        super(context);
        this.video = video;
        setImportantForAccessibility(View.IMPORTANT_FOR_ACCESSIBILITY_NO);
    }

    void update(long handle, int width, int height) {
        if (session != handle) {
            clear();
            session = handle;
            shape = null;
        }
        if (handle == 0 || width <= 0 || height <= 0) {
            clear();
            return;
        }
        int[] state = Native.cursorState(handle, shapeId, shape != null);
        if (state == null || state.length < 8) {
            return;
        }
        Bitmap previous = shape;
        int w = state[4], h = state[5];
        if (w == 0 || h == 0) {
            shape = null;
        } else if (w <= 256 && h <= 256 && state.length == 8 + w * h) {
            shape = Bitmap.createBitmap(state, 8, w, w, h, Bitmap.Config.ARGB_8888);
            shapeId = state[3];
        }
        boolean nextVisible = state[0] != 0 && shape != null;
        boolean changed = nextVisible != visible || nextVisible && (state[1] != x || state[2] != y
                || shape != previous || width != videoWidth || height != videoHeight);
        visible = nextVisible;
        x = state[1];
        y = state[2];
        hotX = state[6];
        hotY = state[7];
        videoWidth = width;
        videoHeight = height;
        if (changed) postInvalidateOnAnimation();
    }

    void clear() {
        if (!visible) return;
        visible = false;
        invalidate();
    }

    @Override
    protected void onDraw(Canvas canvas) {
        if (!visible || shape == null || video.getWidth() <= 0 || video.getHeight() <= 0) return;
        canvas.save();
        canvas.clipRect(video.getLeft(), video.getTop(), video.getRight(), video.getBottom());
        canvas.translate(video.getLeft(), video.getTop());
        canvas.scale((float) video.getWidth() / videoWidth, (float) video.getHeight() / videoHeight);
        canvas.drawBitmap(shape, x - hotX, y - hotY, paint);
        canvas.restore();
    }
}
