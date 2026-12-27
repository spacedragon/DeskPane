use super::{
    d3d11_ayuv::D3d11AyuvConverter,
    d3d11_nv12::{upload_cursor_texture, D3d11Nv12Converter, Plan1CursorOverlay},
    ColorMatrix,
};
use windows::Win32::{
    Foundation::HMODULE,
    Graphics::{Direct3D::D3D_DRIVER_TYPE_HARDWARE, Direct3D11::*},
};

fn read_masked_color(ayuv: bool) {
    let (mut device, mut context) = (None, None);
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .unwrap();
    }
    let device = device.unwrap();
    let context = context.unwrap();
    let (base, _) =
        upload_cursor_texture(&device, 64, 64, &[64, 64, 64, 255].repeat(4096)).unwrap();
    let overlay = Plan1CursorOverlay {
        masked: true,
        x: 0,
        y: 0,
        width: 4,
        height: 1,
        shape_id: 1,
        bgra_pixels: vec![
            17, 64, 192, 255, 64, 64, 64, 255, 128, 128, 128, 255, 97, 97, 97, 0,
        ],
    };
    let matrix = ColorMatrix::Bt709FullRange;
    let output = if ayuv {
        D3d11AyuvConverter::new(&device, &context, 64, 64, matrix)
            .unwrap()
            .convert(&base, Some(&overlay))
            .unwrap()
    } else {
        D3d11Nv12Converter::new(&device, &context, 64, 64, matrix)
            .unwrap()
            .convert(&base, Some(&overlay))
            .unwrap()
    };
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    let mut staging = None;
    let mut data = D3D11_MAPPED_SUBRESOURCE::default();
    let luma: [u8; 4] = unsafe {
        output.GetDesc(&mut desc);
        desc.BindFlags = 0;
        desc.MiscFlags = 0;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .unwrap();
        let staging = staging.unwrap();
        context.CopyResource(&staging, &output);
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut data))
            .unwrap();
        let y = std::array::from_fn(|i| {
            *data
                .pData
                .cast::<u8>()
                .add(if ayuv { 4 * i + 2 } else { i })
        });
        context.Unmap(&staging, 0);
        y
    };
    // XOR yields RGB (128, 0, 81), black, and gray 192. Alpha zero replaces.
    assert_eq!(luma, [33, 0, 192, 97]);
}

#[test]
#[ignore = "requires a D3D11 adapter with NV12 UAV support"]
fn masked_color_nv12() {
    read_masked_color(false);
}

#[test]
#[ignore = "requires a D3D11 adapter with AYUV UAV support"]
fn masked_color_ayuv() {
    read_masked_color(true);
}
