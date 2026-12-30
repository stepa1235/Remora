/* X11 helpers for the two private Xvfb instances in run.sh. */
#define _GNU_SOURCE
#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/XTest.h>
#include <X11/keysym.h>
#include <assert.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

enum { WIDTH = 880, HEIGHT = 556 };

struct screen {
    Display *d;
    Window root;
    Window clipboard;
    GC gc;
};

struct screen *open_screen(int number, int server_pid)
{
    assert((number == 71 || number == 72) && server_pid > 1);
    Display *d = XOpenDisplay(number == 71 ? ":71" : ":72");
    if (!d)
        return NULL;

    /* Only the X server spawned by this test may receive input. */
    struct ucred peer;
    socklen_t len = sizeof(peer);
    assert(getsockopt(ConnectionNumber(d), SOL_SOCKET, SO_PEERCRED, &peer, &len) == 0);
    assert(peer.pid == server_pid && peer.uid == getuid());
    int event, error, major, minor;
    assert(XTestQueryExtension(d, &event, &error, &major, &minor));
    assert(DisplayWidth(d, 0) == 1280 && DisplayHeight(d, 0) == 720);
    struct screen *s = calloc(1, sizeof(*s));
    assert(s);
    s->d = d;
    s->root = DefaultRootWindow(d);
    s->clipboard = XCreateSimpleWindow(d, s->root, 0, 0, 1, 1, 0, 0, 0);
    s->gc = XCreateGC(d, s->root, 0, NULL);
    XSync(d, False);
    return s;
}

void close_screen(struct screen *s)
{
    XCloseDisplay(s->d);
    free(s);
}

int focus_remora(struct screen *s)
{
    Display *d = s->d;
    Window root, parent, *children = NULL, window = None;
    unsigned count;
    assert(XQueryTree(d, s->root, &root, &parent, &children, &count));
    for (unsigned i = 0; i < count; ++i) {
        char *title = NULL;
        XWindowAttributes attr;
        if (!XGetWindowAttributes(d, children[i], &attr) || attr.map_state != IsViewable)
            continue;
        if (XFetchName(d, children[i], &title) && title && !strcmp(title, "Remora"))
            window = children[i];
        if (title)
            XFree(title);
    }
    if (children)
        XFree(children);
    if (!window)
        return 0;
    XMoveResizeWindow(d, window, 0, 0, WIDTH, HEIGHT);
    XSetInputFocus(d, window, RevertToParent, CurrentTime);
    XTestFakeMotionEvent(d, 0, 900, 600, CurrentTime);
    XSync(d, False);
    return 1;
}

void pixels(struct screen *s, unsigned char *dst, size_t capacity)
{
    XImage *img = XGetImage(s->d, s->root, 0, 0, WIDTH, HEIGHT, AllPlanes, ZPixmap);
    assert(img && img->bits_per_pixel == 32 && img->byte_order == LSBFirst);
    assert(img->bytes_per_line == WIDTH * 4 && capacity == WIDTH * HEIGHT * 4);
    memcpy(dst, img->data, capacity);
    XDestroyImage(img);
}

/* Both markers are outside the app window on the 1280x720 virtual root. */
void paint(struct screen *s, unsigned long top, unsigned long bottom)
{
    XSetForeground(s->d, s->gc, top);
    XFillRectangle(s->d, s->root, s->gc, 950, 125, 280, 213);
    XSetForeground(s->d, s->gc, bottom);
    XFillRectangle(s->d, s->root, s->gc, 950, 370, 280, 213);
    XSync(s->d, False);
}

void move_pointer(struct screen *s, int x, int y)
{
    assert(XTestFakeMotionEvent(s->d, 0, x, y, CurrentTime));
    XSync(s->d, False);
}

void click(struct screen *s, int x, int y)
{
    move_pointer(s, x, y);
    assert(XTestFakeButtonEvent(s->d, 1, True, 10));
    assert(XTestFakeButtonEvent(s->d, 1, False, 20));
    XSync(s->d, False);
}

void position(struct screen *s, int *out)
{
    Window root, window;
    int x, y;
    unsigned mask;
    assert(XQueryPointer(s->d, s->root, &root, &window, &out[0], &out[1], &x, &y, &mask));
}

static void key(struct screen *s, KeySym sym, int down)
{
    KeyCode code = XKeysymToKeycode(s->d, sym);
    assert(code && XTestFakeKeyEvent(s->d, code, down, 1));
}

static void press(struct screen *s, KeySym sym)
{
    key(s, sym, True);
    key(s, sym, False);
}

void type_loopback(struct screen *s)
{
    key(s, XK_Control_L, True);
    press(s, XK_a);
    key(s, XK_Control_L, False);
    for (const char *p = "127.0.0.1"; *p; ++p)
        press(s, *p);
    XSync(s->d, False);
}

/* Read the host's Copy button result without touching a clipboard manager. */
int copy_link(struct screen *s, char *buffer, int length)
{
    Display *d = s->d;
    Atom selection = XInternAtom(d, "CLIPBOARD", False);
    Atom target = XInternAtom(d, "UTF8_STRING", False);
    Atom property = XInternAtom(d, "REMORA_TEST_READ", False);
    if (!XGetSelectionOwner(d, selection))
        return 0;
    XConvertSelection(d, selection, target, property, s->clipboard, CurrentTime);
    XFlush(d);
    for (int n = 0; n < 100; ++n) {
        while (XPending(d)) {
            XEvent event;
            XNextEvent(d, &event);
            if (event.type != SelectionNotify || event.xselection.property != property)
                continue;
            unsigned char *data = NULL;
            unsigned long count, left;
            Atom actual;
            int format;
            int status = XGetWindowProperty(d, s->clipboard, property, 0, length / 4, True,
                                            AnyPropertyType, &actual, &format, &count, &left, &data);
            assert(status == Success && data && format == 8 && !left && count < (unsigned)length);
            memcpy(buffer, data, count);
            XFree(data);
            return (int)count;
        }
        usleep(10000);
    }
    return 0;
}

/* Serve one in-memory Ctrl+V on the viewer's independent X display. */
int paste(struct screen *s, const char *text)
{
    Display *d = s->d;
    Atom selection = XInternAtom(d, "CLIPBOARD", False);
    Atom targets = XInternAtom(d, "TARGETS", False);
    Atom formats[] = {
        targets, XInternAtom(d, "UTF8_STRING", False), XA_STRING,
        XInternAtom(d, "text/plain;charset=utf-8", False), XInternAtom(d, "text/plain", False),
    };
    XSetSelectionOwner(d, selection, s->clipboard, CurrentTime);
    assert(XGetSelectionOwner(d, selection) == s->clipboard);
    key(s, XK_Control_L, True);
    press(s, XK_a);
    press(s, XK_v);
    key(s, XK_Control_L, False);
    XFlush(d);
    int sent = 0;
    for (int n = 0; n < 200 && !sent; ++n) {
        while (XPending(d)) {
            XEvent event;
            XNextEvent(d, &event);
            if (event.type != SelectionRequest || event.xselectionrequest.selection != selection)
                continue;
            XSelectionRequestEvent *q = &event.xselectionrequest;
            XEvent reply = {0};
            reply.xselection = (XSelectionEvent){
                .type = SelectionNotify, .display = d, .requestor = q->requestor,
                .selection = q->selection, .target = q->target, .time = q->time,
            };
            Atom prop = q->property ? q->property : q->target;
            if (q->target == targets) {
                XChangeProperty(d, q->requestor, prop, XA_ATOM, 32, PropModeReplace,
                                (unsigned char *)formats, sizeof(formats) / sizeof(*formats));
                reply.xselection.property = prop;
            } else {
                for (unsigned i = 1; i < sizeof(formats) / sizeof(*formats); ++i) {
                    if (q->target != formats[i])
                        continue;
                    XChangeProperty(d, q->requestor, prop, q->target, 8, PropModeReplace,
                                    (const unsigned char *)text, strlen(text));
                    reply.xselection.property = prop;
                    sent = 1;
                    break;
                }
            }
            XSendEvent(d, q->requestor, False, 0, &reply);
            XFlush(d);
        }
        usleep(5000);
    }
    XSetSelectionOwner(d, selection, None, CurrentTime);
    XFlush(d);
    return sent;
}
