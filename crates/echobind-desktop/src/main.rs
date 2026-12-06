mod app;
mod icons;
mod launch;
mod presence;
mod repaint;
mod saved;
mod session;
mod theme;
mod trust;
mod video;
mod video_renderer;
#[cfg(target_os = "macos")]
mod video_renderer_macos;
mod widgets;

fn main() -> eframe::Result {
    tracing_subscriber::fmt::init();

    let launch_config = match launch::LaunchConfig::from_env_args() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("echobind-desktop: {error}");
            std::process::exit(2);
        }
    };

    let wgpu_options =
        eframe::WgpuConfiguration::default().with_surface_config(eframe::SurfaceConfig {
            present_mode: eframe::wgpu::PresentMode::AutoNoVsync,
            desired_maximum_frame_latency: Some(1),
        });
    #[cfg(target_os = "windows")]
    let wgpu_options = {
        let mut wgpu_options = wgpu_options;
        let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut wgpu_options.wgpu_setup else {
            unreachable!("the default eframe setup creates a new wgpu instance")
        };
        // Keep the UI and the DXGI/NVENC capture pipeline on DirectX. Letting
        // wgpu prefer Vulkan creates two graphics API queues on the same GPU,
        // which adds avoidable scheduling and synchronization contention while
        // a game is rendering.
        setup.instance_descriptor.backends = eframe::wgpu::Backends::DX12;
        wgpu_options
    };
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 760.0])
            .with_min_inner_size([720.0, 520.0]),
        wgpu_options,
        ..Default::default()
    };

    eframe::run_native(
        "Echobind",
        options,
        Box::new(move |creation_context| {
            Ok(Box::new(app::EchobindApp::new_with_launch(
                creation_context,
                launch_config,
            )))
        }),
    )
}
