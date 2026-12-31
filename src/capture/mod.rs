pub mod audio;
pub mod dxgi;

use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};

#[derive(Clone, Debug)]
pub struct MonitorInfo {
    pub index: usize,
    pub adapter_index: u32,
    pub output_index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
}

impl MonitorInfo {
    pub fn display_label(&self) -> String {
        format!(
            "Display {} — {} ({}x{})",
            self.index + 1,
            self.name,
            self.width,
            self.height
        )
    }
}

/// Enumerate all connected display outputs across all DXGI adapters.
pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    let mut monitors = Vec::new();
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        log::error!("CreateDXGIFactory1 failed while enumerating monitors");
        return monitors;
    };

    let mut adapter_index = 0u32;
    loop {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(adapter_index) }) else {
            break;
        };
        let adapter_name = unsafe {
            adapter
                .GetDesc1()
                .map(|d| wide_cstr_to_string(&d.Description))
                .unwrap_or_else(|_| format!("GPU {}", adapter_index))
        };

        let mut output_index = 0u32;
        loop {
            let Ok(output) = (unsafe { adapter.EnumOutputs(output_index) }) else {
                break;
            };
            if let Ok(desc) = unsafe { output.GetDesc() } {
                let rect = desc.DesktopCoordinates;
                let width = (rect.right - rect.left).max(0) as u32;
                let height = (rect.bottom - rect.top).max(0) as u32;
                let dev_name = wide_cstr_to_string(&desc.DeviceName);
                let short_name = dev_name
                    .rsplit('\\')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&adapter_name)
                    .to_string();

                monitors.push(MonitorInfo {
                    index: monitors.len(),
                    adapter_index,
                    output_index,
                    name: format!("{} [{}]", short_name, adapter_name.trim()),
                    width,
                    height,
                });
            }
            output_index += 1;
        }
        adapter_index += 1;
    }

    monitors
}

fn wide_cstr_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}
