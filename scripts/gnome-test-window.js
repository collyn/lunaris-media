#!/usr/bin/env -S gjs -m
// A window for the GNOME live tests (src/capture/linux_gnome_live_tests.rs):
// one solid colour, a known title, size and application id, and a dialog
// of it when asked. It is drawn again ten times a second, as an application
// that changes would be: the compositor sends pictures of it only then.
//   gnome-test-window.js <app-id> <title> <width> <height> <#rrggbb> [dialog title]
import Gtk from 'gi://Gtk?version=4.0';
import Gdk from 'gi://Gdk?version=4.0';
import GLib from 'gi://GLib';
import System from 'system';

const [appId, title, width, height, color, dialogTitle] = ARGV;
const rgba = new Gdk.RGBA();
rgba.parse(color);

/// A surface of the colour, drawn again every 100 ms.
function solid() {
    const area = new Gtk.DrawingArea({hexpand: true, vexpand: true});
    area.set_draw_func((_, cr) => {
        cr.setSourceRGBA(rgba.red, rgba.green, rgba.blue, 1);
        cr.paint();
    });
    GLib.timeout_add(GLib.PRIORITY_DEFAULT, 100, () => {
        area.queue_draw();
        return GLib.SOURCE_CONTINUE;
    });
    return area;
}

const app = new Gtk.Application({application_id: appId});
app.connect('activate', () => {
    const win = new Gtk.ApplicationWindow({application: app, title,
        default_width: Number(width), default_height: Number(height)});
    win.set_child(solid());
    win.present();
    if (dialogTitle) {
        GLib.timeout_add(GLib.PRIORITY_DEFAULT, 500, () => {
            const dlg = new Gtk.Window({title: dialogTitle, transient_for: win, modal: true,
                default_width: 300, default_height: 150});
            dlg.set_child(solid());
            dlg.present();
            return GLib.SOURCE_REMOVE;
        });
    }
});
app.run([System.programInvocationName]);
