//! Shared host-side `wgpu` buffer, bind-group, pipeline, dispatch, and staging
//! readback helpers used across `compute.rs`, `va_compute.rs`, and
//! `ul_compute.rs` (`#604`).

use wgpu::util::DeviceExt;

/// Construct a compute-stage storage buffer bind-group layout entry.
pub(super) fn storage_entry(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

/// Construct a compute-stage uniform buffer bind-group layout entry.
pub(super) fn uniform_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

/// Create a read-only `STORAGE` buffer initialized from a `bytemuck::Pod` slice.
pub(super) fn create_storage_init<T: bytemuck::Pod>(
    device: &wgpu::Device,
    label: &str,
    data: &[T],
) -> wgpu::Buffer {
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some(label),
        contents: bytemuck::cast_slice(data),
        usage: wgpu::BufferUsages::STORAGE,
    })
}

/// Create a read-only `STORAGE` buffer from raw bytes, substituting a 4-byte
/// zero sentinel if `data` is empty so WGSL storage bindings stay valid.
pub(super) fn create_storage_bytes_init(
    device: &wgpu::Device,
    label: &str,
    data: &[u8],
) -> wgpu::Buffer {
    let contents: &[u8] = if data.is_empty() { &[0u8; 4] } else { data };
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some(label),
        contents,
        usage: wgpu::BufferUsages::STORAGE,
    })
}

/// Create a device-side read-write `STORAGE | COPY_DST` buffer (optionally with
/// `COPY_SRC` when the buffer will be copied to a staging buffer for readback).
pub(super) fn create_storage_rw(
    device: &wgpu::Device,
    label: &str,
    size: u64,
    copy_src: bool,
) -> wgpu::Buffer {
    let mut usage = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST;
    if copy_src {
        usage |= wgpu::BufferUsages::COPY_SRC;
    }
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage,
        mapped_at_creation: false,
    })
}

/// Create a `UNIFORM | COPY_DST` buffer of `size` bytes.
pub(super) fn create_uniform_buffer(device: &wgpu::Device, label: &str, size: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

/// Create a `MAP_READ | COPY_DST` staging buffer of `size` bytes.
pub(super) fn create_staging_read_buffer(
    device: &wgpu::Device,
    label: &str,
    size: u64,
) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

/// Create a bind group binding `buffers[0..N]` sequentially to bindings `0..N`.
pub(super) fn create_bind_group(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::BindGroupLayout,
    buffers: &[&wgpu::Buffer],
) -> wgpu::BindGroup {
    let entries: Vec<wgpu::BindGroupEntry<'_>> = buffers
        .iter()
        .enumerate()
        .map(|(idx, buf)| wgpu::BindGroupEntry {
            binding: idx as u32,
            resource: buf.as_entire_binding(),
        })
        .collect();
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(label),
        layout,
        entries: &entries,
    })
}

/// Create a compute pipeline for one shader entry point against `layout`.
pub(super) fn create_compute_pipeline(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::PipelineLayout,
    module: &wgpu::ShaderModule,
    entry_point: &str,
) -> wgpu::ComputePipeline {
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        module,
        entry_point: Some(entry_point),
        compilation_options: Default::default(),
        cache: None,
    })
}

/// Record a single compute pass binding group 0 and dispatching `(x, y, z)` workgroups.
pub(super) fn dispatch_compute(
    encoder: &mut wgpu::CommandEncoder,
    label: &str,
    pipeline: &wgpu::ComputePipeline,
    bind_group: &wgpu::BindGroup,
    workgroups: (u32, u32, u32),
) {
    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
        label: Some(label),
        timestamp_writes: None,
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, bind_group, &[]);
    pass.dispatch_workgroups(workgroups.0, workgroups.1, workgroups.2);
}

/// In-flight `map_async(Read)` handle for a single staging buffer, supporting
/// both synchronous readback and double-buffered pipelined submission.
pub(super) struct PendingStagingRead<'a> {
    buffer: &'a wgpu::Buffer,
    byte_len: Option<u64>,
    submission: Option<wgpu::SubmissionIndex>,
    rx: std::sync::mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>,
}

impl<'a> PendingStagingRead<'a> {
    /// Initiate `map_async(Read)` on `buffer` (`0..byte_len` when `Some`, or
    /// the entire buffer when `None`).
    pub(super) fn start(
        buffer: &'a wgpu::Buffer,
        byte_len: Option<u64>,
        submission: Option<wgpu::SubmissionIndex>,
    ) -> Self {
        let slice = match byte_len {
            Some(n) => buffer.slice(0..n),
            None => buffer.slice(..),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        Self {
            buffer,
            byte_len,
            submission,
            rx,
        }
    }

    /// Wait for the GPU submission / map completion, pass the mapped byte view
    /// to `f`, and unconditionally `unmap()` the staging buffer before returning.
    pub(super) fn wait_and_read<R>(
        self,
        device: &wgpu::Device,
        label: &str,
        f: impl FnOnce(&[u8]) -> Result<R, String>,
    ) -> Result<R, String> {
        let poll_type = match self.submission {
            Some(sub_idx) => wgpu::PollType::Wait {
                submission_index: Some(sub_idx),
                timeout: None,
            },
            None => wgpu::PollType::wait_indefinitely(),
        };
        device
            .poll(poll_type)
            .map_err(|e| format!("{label} GPU poll failed: {e}"))?;
        self.rx
            .recv()
            .map_err(|e| format!("{label} map channel failed: {e}"))?
            .map_err(|e| format!("{label} buffer map failed: {e:?}"))?;
        let slice = match self.byte_len {
            Some(n) => self.buffer.slice(0..n),
            None => self.buffer.slice(..),
        };
        let read_res = match slice.get_mapped_range() {
            Ok(data) => f(&data),
            Err(e) => Err(format!("{label} get_mapped_range failed: {e}")),
        };
        self.buffer.unmap();
        read_res
    }
}

/// Synchronously map two staging buffers in one `device.poll`, pass both byte
/// views to `f`, and unconditionally `unmap()` both buffers before returning.
pub(super) fn map_and_read_two_staging<R>(
    device: &wgpu::Device,
    first: (&wgpu::Buffer, u64),
    second: (&wgpu::Buffer, u64),
    label: &str,
    f: impl FnOnce(&[u8], &[u8]) -> Result<R, String>,
) -> Result<R, String> {
    let slice_a = first.0.slice(..first.1);
    let slice_b = second.0.slice(..second.1);
    let (tx_a, rx_a) = std::sync::mpsc::channel();
    let (tx_b, rx_b) = std::sync::mpsc::channel();
    slice_a.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx_a.send(r);
    });
    slice_b.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx_b.send(r);
    });
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(|e| format!("{label} GPU poll failed: {e}"))?;
    rx_a.recv()
        .map_err(|e| format!("{label} first map channel failed: {e}"))?
        .map_err(|e| format!("{label} first map failed: {e:?}"))?;
    rx_b.recv()
        .map_err(|e| format!("{label} second map channel failed: {e}"))?
        .map_err(|e| format!("{label} second map failed: {e:?}"))?;

    let read_res = match (slice_a.get_mapped_range(), slice_b.get_mapped_range()) {
        (Ok(raw_a), Ok(raw_b)) => f(&raw_a, &raw_b),
        (Err(e), _) => Err(format!("{label} first get_mapped_range failed: {e}")),
        (_, Err(e)) => Err(format!("{label} second get_mapped_range failed: {e}")),
    };
    first.0.unmap();
    second.0.unmap();
    read_res
}
