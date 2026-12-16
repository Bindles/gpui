use etagere::AtlasAllocator;
use parking_lot::Mutex;
use windows::Win32::Graphics::{
    Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        ID3D11Device, ID3D11DeviceContext, ID3D11ShaderResourceView, ID3D11Texture2D,
    },
    Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_SAMPLE_DESC,
    },
};

use gpui::{
    AtlasBackend, AtlasInvalidationFlag, AtlasKey, AtlasState, AtlasTextureId, AtlasTextureKind,
    AtlasTextureList, AtlasTile, Bounds, DevicePixels, PlatformAtlas, Point, Size,
};

const DEFAULT_ATLAS_SIZE: Size<DevicePixels> = Size {
    width: DevicePixels(1024),
    height: DevicePixels(1024),
};

const MAX_ATLAS_SIZE: Size<DevicePixels> = Size {
    width: DevicePixels(16384),
    height: DevicePixels(16384),
};

const DEDICATED_TEXTURE_THRESHOLD: i32 = 512;
const MAX_PACKED_TILES_PER_TEXTURE: u32 = 16_384;

fn is_dedicated_size(size: Size<DevicePixels>) -> bool {
    size.width.0 > DEDICATED_TEXTURE_THRESHOLD || size.height.0 > DEDICATED_TEXTURE_THRESHOLD
}

pub(crate) struct DirectXAtlas {
    state: Mutex<AtlasState<DirectXAtlasTextures>>,
    glyphs_invalidated: AtlasInvalidationFlag,
}

struct DirectXAtlasTextures {
    device: ID3D11Device,
    device_context: ID3D11DeviceContext,
    monochrome_textures: AtlasTextureList<DirectXAtlasTexture>,
    polychrome_textures: AtlasTextureList<DirectXAtlasTexture>,
    subpixel_textures: AtlasTextureList<DirectXAtlasTexture>,
    #[cfg(test)]
    upload_count: usize,
}

struct DirectXAtlasTexture {
    id: AtlasTextureId,
    dedicated: bool,
    is_image: bool,
    width: i32,
    byte_size: usize,
    bytes_per_pixel: u32,
    allocator: AtlasAllocator,
    texture: ID3D11Texture2D,
    view: [Option<ID3D11ShaderResourceView>; 1],
    live_atlas_keys: u32,
    pending_upload: Option<PendingAtlasUpload>,
}

struct PendingAtlasUpload {
    pixels: Vec<u8>,
    dirty: Option<DirtyRect>,
}

#[derive(Clone, Copy)]
struct DirtyRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl DirtyRect {
    fn from_bounds(bounds: Bounds<DevicePixels>) -> Self {
        Self {
            left: bounds.left().0,
            top: bounds.top().0,
            right: bounds.right().0,
            bottom: bounds.bottom().0,
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }
}

impl DirectXAtlas {
    pub(crate) fn new(device: &ID3D11Device, device_context: &ID3D11DeviceContext) -> Self {
        let state = AtlasState::new(DirectXAtlasTextures {
            device: device.clone(),
            device_context: device_context.clone(),
            monochrome_textures: Default::default(),
            polychrome_textures: Default::default(),
            subpixel_textures: Default::default(),
            #[cfg(test)]
            upload_count: 0,
        });
        let glyphs_invalidated = state.glyphs_invalidated_flag();
        DirectXAtlas {
            state: Mutex::new(state),
            glyphs_invalidated,
        }
    }

    /// Returns the view backing `id`, or `None` once every tile in it has been
    /// removed. A scene can still reference such a texture when a cached view
    /// replays a paint from before the image was dropped, so callers must skip
    /// those sprites rather than assume the texture exists.
    pub(crate) fn get_texture_view(
        &self,
        id: AtlasTextureId,
    ) -> Option<[Option<ID3D11ShaderResourceView>; 1]> {
        let mut lock = self.state.lock();
        lock.backend.flush();
        let texture = lock.backend.texture(id)?;
        Some(texture.view.clone())
    }

    #[cfg(test)]
    pub(crate) fn upload_count(&self) -> usize {
        self.state.lock().backend.upload_count
    }

    pub(crate) fn handle_device_lost(
        &self,
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
    ) {
        self.state.lock().clear(|textures| {
            textures.device = device.clone();
            textures.device_context = device_context.clone();
            textures.monochrome_textures = AtlasTextureList::default();
            textures.polychrome_textures = AtlasTextureList::default();
            textures.subpixel_textures = AtlasTextureList::default();
            #[cfg(test)]
            {
                textures.upload_count = 0;
            }
        });
    }
}

impl PlatformAtlas for DirectXAtlas {
    fn get_or_insert_with<'a>(
        &self,
        key: AtlasKey,
        build: &mut dyn FnMut() -> anyhow::Result<
            Option<(Size<DevicePixels>, std::borrow::Cow<'a, [u8]>)>,
        >,
    ) -> anyhow::Result<Option<AtlasTile>> {
        self.state.lock().get_or_insert_with(key, build)
    }

    fn remove(&self, key: &AtlasKey) {
        self.state.lock().remove(key);
    }

    fn remove_where(&self, predicate: &mut dyn FnMut(&AtlasKey) -> bool) {
        self.state.lock().remove_where(predicate);
    }

    fn texture_bytes(&self, texture_id: AtlasTextureId) -> usize {
        self.state.lock().texture_bytes(texture_id)
    }

    fn take_glyphs_invalidated(&self) -> bool {
        self.glyphs_invalidated.take()
    }
}

impl AtlasBackend for DirectXAtlasTextures {
    fn insert(
        &mut self,
        kind: AtlasTextureKind,
        is_image: bool,
        size: Size<DevicePixels>,
        bytes: &[u8],
    ) -> anyhow::Result<AtlasTile> {
        let tile = self
            .allocate(size, kind, is_image)
            .ok_or_else(|| anyhow::anyhow!("failed to allocate"))?;
        let device_context = self.device_context.clone();
        let texture = self
            .texture_mut(tile.texture_id)
            .ok_or_else(|| anyhow::anyhow!("allocated tile refers to a missing texture"))?;
        texture.queue_upload(&device_context, tile.bounds, bytes);
        Ok(tile)
    }

    fn remove(&mut self, tile: AtlasTile) {
        let id = tile.texture_id;

        let textures = match id.kind {
            AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
            AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
            AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
        };

        let Some(texture_slot) = textures.textures.get_mut(id.index as usize) else {
            return;
        };

        if let Some(mut texture) = texture_slot.take() {
            texture.allocator.deallocate(tile.tile_id.into());
            texture.decrement_ref_count();
            if texture.is_unreferenced() {
                textures.free_list.push(texture.id.index as usize);
            } else {
                *texture_slot = Some(texture);
            }
        }
    }

    fn texture_bytes(&self, texture_id: AtlasTextureId) -> usize {
        self.texture(texture_id)
            .map_or(0, |texture| texture.byte_size)
    }
}

impl DirectXAtlasTextures {
    fn allocate(
        &mut self,
        size: Size<DevicePixels>,
        texture_kind: AtlasTextureKind,
        is_image: bool,
    ) -> Option<AtlasTile> {
        if size.width.0 <= 0
            || size.height.0 <= 0
            || size.width > MAX_ATLAS_SIZE.width
            || size.height > MAX_ATLAS_SIZE.height
        {
            return None;
        }
        let dedicated = is_dedicated_size(size);
        if !dedicated {
            let textures = match texture_kind {
                AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
                AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
                AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
            };

            if let Some(tile) = textures
                .iter_mut()
                .rev()
                .filter(|texture| !texture.dedicated && texture.is_image == is_image)
                .find_map(|texture| texture.allocate(size))
            {
                return Some(tile);
            }
        }

        let texture = self.push_texture(size, texture_kind, dedicated, is_image)?;
        texture.allocate(size)
    }

    fn push_texture(
        &mut self,
        min_size: Size<DevicePixels>,
        kind: AtlasTextureKind,
        dedicated: bool,
        is_image: bool,
    ) -> Option<&mut DirectXAtlasTexture> {
        let size = if dedicated {
            min_size.min(&MAX_ATLAS_SIZE)
        } else {
            DEFAULT_ATLAS_SIZE
        };
        let pixel_format;
        let bind_flag;
        let bytes_per_pixel;
        match kind {
            AtlasTextureKind::Monochrome => {
                pixel_format = DXGI_FORMAT_R8_UNORM;
                bind_flag = D3D11_BIND_SHADER_RESOURCE;
                bytes_per_pixel = 1;
            }
            AtlasTextureKind::Polychrome => {
                pixel_format = DXGI_FORMAT_B8G8R8A8_UNORM;
                bind_flag = D3D11_BIND_SHADER_RESOURCE;
                bytes_per_pixel = 4;
            }
            AtlasTextureKind::Subpixel => {
                pixel_format = DXGI_FORMAT_R8G8B8A8_UNORM;
                bind_flag = D3D11_BIND_SHADER_RESOURCE;
                bytes_per_pixel = 4;
            }
        }
        let texture_desc = D3D11_TEXTURE2D_DESC {
            Width: size.width.0 as u32,
            Height: size.height.0 as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: pixel_format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind_flag.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        unsafe {
            // This only returns None if the device is lost, which we will recreate later.
            // So it's ok to return None here.
            self.device
                .CreateTexture2D(&texture_desc, None, Some(&mut texture))
                .ok()?;
        }
        let texture = texture.unwrap();

        let texture_list = match kind {
            AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
            AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
            AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
        };
        let index = texture_list.free_list.pop();
        let view = unsafe {
            let mut view = None;
            self.device
                .CreateShaderResourceView(&texture, None, Some(&mut view))
                .ok()?;
            [view]
        };
        let byte_size = (size.width.0 as usize)
            .saturating_mul(size.height.0 as usize)
            .saturating_mul(bytes_per_pixel as usize);
        let atlas_texture = DirectXAtlasTexture {
            id: AtlasTextureId {
                index: index.unwrap_or(texture_list.textures.len()) as u32,
                kind,
            },
            dedicated,
            is_image,
            width: size.width.0,
            byte_size,
            bytes_per_pixel,
            allocator: AtlasAllocator::new(device_size_to_etagere(size)),
            texture,
            view,
            live_atlas_keys: 0,
            pending_upload: None,
        };
        if let Some(ix) = index {
            texture_list.textures[ix] = Some(atlas_texture);
            texture_list.textures.get_mut(ix).unwrap().as_mut()
        } else {
            texture_list.textures.push(Some(atlas_texture));
            texture_list.textures.last_mut().unwrap().as_mut()
        }
    }

    fn texture(&self, id: AtlasTextureId) -> Option<&DirectXAtlasTexture> {
        let textures = match id.kind {
            AtlasTextureKind::Monochrome => &self.monochrome_textures,
            AtlasTextureKind::Polychrome => &self.polychrome_textures,
            AtlasTextureKind::Subpixel => &self.subpixel_textures,
        };
        textures.textures.get(id.index as usize)?.as_ref()
    }

    fn texture_mut(&mut self, id: AtlasTextureId) -> Option<&mut DirectXAtlasTexture> {
        let textures = match id.kind {
            AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
            AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
            AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
        };
        textures.textures.get_mut(id.index as usize)?.as_mut()
    }

    /// Uploads each packed atlas page's accumulated glyphs in one call.
    fn flush(&mut self) {
        let device_context = self.device_context.clone();
        let mut upload_count = 0;
        for textures in [
            &mut self.monochrome_textures,
            &mut self.polychrome_textures,
            &mut self.subpixel_textures,
        ] {
            for texture in textures.textures.iter_mut().flatten() {
                if texture.flush(&device_context) {
                    upload_count += 1;
                }
            }
        }
        #[cfg(test)]
        {
            self.upload_count += upload_count;
        }
        let _ = upload_count;
    }
}

impl DirectXAtlasTexture {
    fn allocate(&mut self, size: Size<DevicePixels>) -> Option<AtlasTile> {
        if !self.dedicated && self.live_atlas_keys >= MAX_PACKED_TILES_PER_TEXTURE {
            return None;
        }
        let allocation = self.allocator.allocate(device_size_to_etagere(size))?;
        let tile = AtlasTile {
            texture_id: self.id,
            tile_id: allocation.id.into(),
            bounds: Bounds {
                origin: etagere_point_to_device(allocation.rectangle.min),
                size,
            },
            padding: 0,
        };
        self.live_atlas_keys += 1;
        Some(tile)
    }

    fn queue_upload(
        &mut self,
        device_context: &ID3D11DeviceContext,
        bounds: Bounds<DevicePixels>,
        bytes: &[u8],
    ) {
        // `UpdateSubresource` reads `row_pitch * height` bytes from `bytes` based on the
        // `D3D11_BOX` below. If the caller hands us a slice shorter than that, the driver would
        // over-read past the end of the source buffer (potentially by multiple megabytes), so bail
        // out instead. This is a first-insert path rather than a per-frame one, so the check is
        // effectively free.
        let row_bytes = bounds.size.width.to_bytes(self.bytes_per_pixel as u8) as usize;
        let expected = row_bytes * bounds.size.height.0.max(0) as usize;
        if bytes.len() < expected {
            log::error!(
                "DirectXAtlasTexture::queue_upload: source slice is {} bytes but the {}x{} region \
                 requires {} bytes; skipping upload to avoid a driver over-read",
                bytes.len(),
                bounds.size.width.0,
                bounds.size.height.0,
                expected,
            );
            return;
        }
        if self.dedicated {
            self.upload_now(device_context, bounds, bytes);
            return;
        }

        let width = self.width.max(0) as usize;
        let height = self.byte_size / (width * self.bytes_per_pixel as usize);
        let left = bounds.left().0;
        let top = bounds.top().0;
        let tile_width = bounds.size.width.0;
        let tile_height = bounds.size.height.0;
        if left < 0
            || top < 0
            || tile_width < 0
            || tile_height < 0
            || left as usize + tile_width as usize > width
            || top as usize + tile_height as usize > height
        {
            log::error!(
                "DirectXAtlasTexture::queue_upload: tile bounds {bounds:?} exceed the atlas page"
            );
            return;
        }

        let bytes_per_pixel = self.bytes_per_pixel as usize;
        let page_row_pitch = width * bytes_per_pixel;
        let pending = self
            .pending_upload
            .get_or_insert_with(|| PendingAtlasUpload {
                pixels: vec![0; self.byte_size],
                dirty: None,
            });
        for row in 0..tile_height as usize {
            let source_start = row * row_bytes;
            let destination_start =
                (top as usize + row) * page_row_pitch + left as usize * bytes_per_pixel;
            pending.pixels[destination_start..destination_start + row_bytes]
                .copy_from_slice(&bytes[source_start..source_start + row_bytes]);
        }
        let new_dirty = DirtyRect::from_bounds(bounds);
        pending.dirty = Some(match pending.dirty {
            Some(dirty) => dirty.union(new_dirty),
            None => new_dirty,
        });
    }

    fn flush(&mut self, device_context: &ID3D11DeviceContext) -> bool {
        let Some(pending) = self.pending_upload.as_mut() else {
            return false;
        };
        let Some(dirty) = pending.dirty.take() else {
            return false;
        };
        let width = self.width.max(0) as usize;
        let bytes_per_pixel = self.bytes_per_pixel as usize;
        let page_row_pitch = width * bytes_per_pixel;
        let offset = dirty.top as usize * page_row_pitch + dirty.left as usize * bytes_per_pixel;
        unsafe {
            device_context.UpdateSubresource(
                &self.texture,
                0,
                Some(&D3D11_BOX {
                    left: dirty.left as u32,
                    top: dirty.top as u32,
                    front: 0,
                    right: dirty.right as u32,
                    bottom: dirty.bottom as u32,
                    back: 1,
                }),
                pending.pixels.as_ptr().add(offset) as _,
                page_row_pitch as u32,
                0,
            );
        }
        true
    }

    fn upload_now(
        &self,
        device_context: &ID3D11DeviceContext,
        bounds: Bounds<DevicePixels>,
        bytes: &[u8],
    ) {
        unsafe {
            device_context.UpdateSubresource(
                &self.texture,
                0,
                Some(&D3D11_BOX {
                    left: bounds.left().0 as u32,
                    top: bounds.top().0 as u32,
                    front: 0,
                    right: bounds.right().0 as u32,
                    bottom: bounds.bottom().0 as u32,
                    back: 1,
                }),
                bytes.as_ptr() as _,
                bounds.size.width.to_bytes(self.bytes_per_pixel as u8),
                0,
            );
        }
    }

    fn decrement_ref_count(&mut self) {
        self.live_atlas_keys -= 1;
    }

    fn is_unreferenced(&mut self) -> bool {
        self.live_atlas_keys == 0
    }
}

fn device_size_to_etagere(size: Size<DevicePixels>) -> etagere::Size {
    etagere::Size::new(size.width.into(), size.height.into())
}

fn etagere_point_to_device(value: etagere::Point) -> Point<DevicePixels> {
    Point {
        x: DevicePixels::from(value.x),
        y: DevicePixels::from(value.y),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{ImageId, RenderImageParams};
    use std::borrow::Cow;
    use windows::Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_WARP,
            Direct3D11::{D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice},
        },
    };

    fn create_atlas() -> DirectXAtlas {
        let mut device: Option<ID3D11Device> = None;
        let mut device_context: Option<ID3D11DeviceContext> = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut device_context),
            )
        }
        .expect("failed to create a WARP Direct3D 11 device");
        DirectXAtlas::new(
            &device.expect("D3D11CreateDevice returned no device"),
            &device_context.expect("D3D11CreateDevice returned no device context"),
        )
    }

    fn make_image_key(image_id: usize) -> AtlasKey {
        AtlasKey::Image(RenderImageParams {
            image_id: ImageId(image_id),
            frame_index: 0,
        })
    }

    fn insert_tile(atlas: &DirectXAtlas, key: AtlasKey, size: Size<DevicePixels>) -> AtlasTile {
        atlas
            .get_or_insert_with(key, &mut || {
                let byte_count = (size.width.0 as usize) * (size.height.0 as usize) * 4;
                Ok(Some((size, Cow::Owned(vec![0u8; byte_count]))))
            })
            .expect("allocation should succeed")
            .expect("callback returns Some")
    }

    fn insert_existing_tile(
        atlas: &DirectXAtlas,
        key: AtlasKey,
        size: Size<DevicePixels>,
        bytes: &[u8],
    ) -> AtlasTile {
        atlas
            .get_or_insert_with(key, &mut || Ok(Some((size, Cow::Owned(bytes.to_vec())))))
            .expect("allocation should succeed")
            .expect("callback returns Some")
    }

    fn read_pixel(atlas: &DirectXAtlas, texture_id: AtlasTextureId, x: i32, y: i32) -> [u8; 4] {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_USAGE_STAGING,
        };

        let state = atlas.state.lock();
        let backend = &state.backend;
        let texture = backend.texture(texture_id).unwrap();
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.texture.GetDesc(&mut desc) };
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..desc
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe {
            backend
                .device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                .unwrap();
            let staging = staging.unwrap();
            backend
                .device_context
                .CopyResource(&staging, &texture.texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            backend
                .device_context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            let ptr = (mapped.pData as *const u8)
                .add(y as usize * mapped.RowPitch as usize + x as usize * 4);
            let pixel = std::slice::from_raw_parts(ptr, 4).try_into().unwrap();
            backend.device_context.Unmap(&staging, 0);
            pixel
        }
    }

    #[test]
    fn test_packed_tile_uploads_are_coalesced_per_page() {
        let atlas = create_atlas();
        let size = Size {
            width: DevicePixels(8),
            height: DevicePixels(8),
        };
        let make_bytes = |value: u8| {
            let mut bytes = Vec::with_capacity(8 * 8 * 4);
            for _ in 0..64 {
                bytes.extend_from_slice(&[
                    value,
                    value.wrapping_add(1),
                    value.wrapping_add(2),
                    255,
                ]);
            }
            bytes
        };

        let mut tiles = Vec::new();
        for index in 0..6u8 {
            let bytes = make_bytes(index * 20);
            let expected: [u8; 4] = bytes[0..4].try_into().unwrap();
            let tile =
                insert_existing_tile(&atlas, make_image_key(100 + index as usize), size, &bytes);
            tiles.push((tile, expected));
        }
        let texture_id = tiles[0].0.texture_id;
        assert!(tiles.iter().all(|(tile, _)| tile.texture_id == texture_id));
        assert_eq!(atlas.upload_count(), 0);

        assert!(atlas.get_texture_view(texture_id).is_some());
        assert_eq!(atlas.upload_count(), 1);
        for (tile, expected) in &tiles {
            assert_eq!(
                &read_pixel(
                    &atlas,
                    texture_id,
                    tile.bounds.origin.x.0,
                    tile.bounds.origin.y.0
                ),
                expected
            );
        }

        let mut second_batch = Vec::new();
        for index in 6..10u8 {
            let bytes = make_bytes(index * 20);
            let expected: [u8; 4] = bytes[0..4].try_into().unwrap();
            let tile =
                insert_existing_tile(&atlas, make_image_key(100 + index as usize), size, &bytes);
            assert_eq!(tile.texture_id, texture_id);
            second_batch.push((tile, expected));
        }
        assert_eq!(atlas.upload_count(), 1);

        assert!(atlas.get_texture_view(texture_id).is_some());
        assert_eq!(atlas.upload_count(), 2);
        for (tile, expected) in tiles.iter().chain(&second_batch) {
            assert_eq!(
                &read_pixel(
                    &atlas,
                    texture_id,
                    tile.bounds.origin.x.0,
                    tile.bounds.origin.y.0
                ),
                expected
            );
        }
    }

    #[test]
    fn test_oversized_tiles_use_dedicated_exact_size_textures() {
        let atlas = create_atlas();

        let wide = Size {
            width: DevicePixels(1400),
            height: DevicePixels(300),
        };
        let small = Size {
            width: DevicePixels(32),
            height: DevicePixels(32),
        };

        let wide_key = make_image_key(1);
        let small_key = make_image_key(2);

        let wide_tile = insert_tile(&atlas, wide_key.clone(), wide);
        let small_tile = insert_tile(&atlas, small_key, small);

        assert_ne!(wide_tile.texture_id, small_tile.texture_id);
        atlas.remove(&wide_key);
        assert!(atlas.get_texture_view(wide_tile.texture_id).is_none());
        assert!(atlas.get_texture_view(small_tile.texture_id).is_some());
    }
}
