//! `dirscape-ui`: the frosted-glass front end. Tray or menu-bar icon, a global-hotkey search
//! popup and the treemap window, all native (winit, wgpu, glyphon). No web views.

mod app;
mod diskdata;
mod engine;
mod gfx;
mod headless;
mod layout;
mod local;
mod model;
mod platform;
mod scene;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

const HELP: &str = "\
dirscape-ui: frosted-glass disk usage explorer and instant file search

USAGE
  dirscape-ui [OPTIONS]
  dirscape-ui --render-png <out.png> --path <dir> [--width 1600 --height 1000]
              [--view treemap|search|popup --query <q>]

OPTIONS
  --path <dir>        Directory to index when no Dirscape service is running
  --local             Never talk to the service; always index in-process
  --no-tray           Do not create the tray / menu-bar icon
  --no-hotkey         Do not register the global hotkey
  --smoke-frames <n>  Render n frames per window, print a summary and exit

HEADLESS RENDER (one offscreen frame over a simulated blurred desktop)
  --render-png <file> Output PNG
  --width <px>        Image width, default 1600
  --height <px>       Image height, default 1000
  --scale <f>         UI scale, default 1
  --view <v>          treemap (default), search (main window with a query), popup or disks
  --demo-disks        With --view disks: a made-up machine instead of this one (for docs)
  --select-disk <n>   With --view disks: select the n-th disk (from 0)
  --query <q>         Query for the search and popup views
  --light             Light theme (default is dark)
  --sunburst          Sunburst instead of treemap
  --color <m>         type (default), age or changed
  --basis <b>         ondisk (default) or logical
  --hover <fx,fy>     Hover point as fractions of the window, to show the tooltip
  --timeout <secs>    Longest wait for the scan, default 120
  -h, --help          This text
";

struct Cli {
    path: Option<PathBuf>,
    local: bool,
    no_tray: bool,
    no_hotkey: bool,
    smoke: Option<u32>,
    render: Option<PathBuf>,
    width: u32,
    height: u32,
    scale: f32,
    view: headless::RenderView,
    query: Option<String>,
    light: bool,
    sunburst: bool,
    color: ui::colors::ColorMode,
    basis: dirscape_proto::SizeBasis,
    hover: Option<(f32, f32)>,
    timeout: u64,
    demo_disks: bool,
    select_disk: Option<usize>,
}

fn parse(args: Vec<String>) -> Result<Cli, String> {
    let mut c = Cli {
        path: None,
        local: false,
        no_tray: false,
        no_hotkey: false,
        smoke: None,
        render: None,
        width: 1600,
        height: 1000,
        scale: 1.0,
        view: headless::RenderView::Treemap,
        query: None,
        light: false,
        sunburst: false,
        color: ui::colors::ColorMode::Type,
        basis: dirscape_proto::SizeBasis::Allocated,
        hover: None,
        timeout: 120,
        demo_disks: false,
        select_disk: None,
    };
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "--path" => c.path = Some(PathBuf::from(val("--path")?)),
            "--local" => c.local = true,
            "--no-tray" => c.no_tray = true,
            "--no-hotkey" => c.no_hotkey = true,
            "--smoke-frames" => c.smoke = Some(val("--smoke-frames")?.parse().map_err(|_| "--smoke-frames takes a number")?),
            "--render-png" => c.render = Some(PathBuf::from(val("--render-png")?)),
            "--width" => c.width = val("--width")?.parse().map_err(|_| "--width takes a number")?,
            "--height" => c.height = val("--height")?.parse().map_err(|_| "--height takes a number")?,
            "--scale" => c.scale = val("--scale")?.parse().map_err(|_| "--scale takes a number")?,
            "--view" => {
                c.view = match val("--view")?.as_str() {
                    "treemap" => headless::RenderView::Treemap,
                    "search" => headless::RenderView::Search,
                    "popup" => headless::RenderView::Popup,
                    "disks" => headless::RenderView::Disks,
                    v => return Err(format!("unknown view '{v}' (treemap, search, popup or disks)")),
                }
            }
            "--query" => c.query = Some(val("--query")?),
            "--light" => c.light = true,
            "--demo-disks" => c.demo_disks = true,
            "--select-disk" => c.select_disk = Some(val("--select-disk")?.parse().map_err(|_| "--select-disk takes a number")?),
            "--sunburst" => c.sunburst = true,
            "--color" => {
                c.color = match val("--color")?.as_str() {
                    "type" => ui::colors::ColorMode::Type,
                    "age" => ui::colors::ColorMode::Age,
                    "changed" => ui::colors::ColorMode::Changed,
                    v => return Err(format!("unknown color mode '{v}' (type, age or changed)")),
                }
            }
            "--basis" => {
                c.basis = match val("--basis")?.as_str() {
                    "ondisk" | "allocated" => dirscape_proto::SizeBasis::Allocated,
                    "logical" => dirscape_proto::SizeBasis::Logical,
                    v => return Err(format!("unknown size basis '{v}' (ondisk or logical)")),
                }
            }
            "--hover" => {
                let v = val("--hover")?;
                let (x, y) = v.split_once(',').ok_or("--hover takes fx,fy")?;
                c.hover = Some((
                    x.trim().parse().map_err(|_| "--hover takes fx,fy")?,
                    y.trim().parse().map_err(|_| "--hover takes fx,fy")?,
                ));
            }
            "--timeout" => c.timeout = val("--timeout")?.parse().map_err(|_| "--timeout takes seconds")?,
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown option '{other}' (try --help)")),
        }
    }
    if c.width == 0 || c.height == 0 || !(c.scale > 0.0) {
        return Err("width, height and scale must be positive".into());
    }
    Ok(c)
}

fn main() -> ExitCode {
    let cli = match parse(std::env::args().skip(1).collect()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("dirscape-ui: {e}");
            return ExitCode::from(2);
        }
    };
    if let Some(out) = cli.render.clone() {
        let disks_view = cli.view == headless::RenderView::Disks;
        let Some(path) = cli.path.clone().or_else(|| disks_view.then(empty_dir)) else {
            eprintln!("dirscape-ui: --render-png needs --path <dir>");
            return ExitCode::from(2);
        };
        let args = headless::RenderArgs {
            out,
            path,
            width: cli.width,
            height: cli.height,
            scale: cli.scale,
            view: cli.view,
            query: cli.query,
            dark: !cli.light,
            sunburst: cli.sunburst,
            color: cli.color,
            basis: cli.basis,
            hover: cli.hover,
            timeout: Duration::from_secs(cli.timeout),
            demo_disks: cli.demo_disks,
            select_disk: cli.select_disk,
        };
        return match headless::render_png(&args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("dirscape-ui: {e}");
                ExitCode::FAILURE
            }
        };
    }
    let smoke = cli.smoke.is_some();
    let code = app::run(app::AppOptions {
        ui: ui::UiOptions { path: cli.path, force_local: cli.local, persist: !smoke },
        smoke_frames: cli.smoke,
        tray: !cli.no_tray && !smoke,
        hotkey: !cli.no_hotkey && !smoke,
    });
    ExitCode::from(code as u8)
}

/// The disk panel needs no index; this gives the in-process engine something tiny to scan.
fn empty_dir() -> PathBuf {
    let d = std::env::temp_dir().join("dirscape-ui-empty");
    let _ = std::fs::create_dir_all(&d);
    d
}
