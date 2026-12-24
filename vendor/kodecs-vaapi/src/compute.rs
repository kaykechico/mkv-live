//! Scaling and converting on a compute queue of its own, away from the graphics queue.
//!
//! Mesa's VA-API video processor blits on the graphics queue, so while a game
//! keeps that queue full every blit waits behind the game's frames and the
//! encode falls to a fraction of the frame rate. The same work as a compute
//! shader on a compute-only queue runs beside the game instead.
//!
//! Only the encoder's own input surface is written here. Mesa does not know that
//! another API wrote a surface, so reading one back through VA-API returns stale
//! pixels; the encoder hardware reads the memory itself and is not affected.
//!
//! shortcut: linear single-object buffers on a GPU with a compute-only queue
//! family; anything else is refused and stays with the video processor. Import
//! images with a modifier when a tiled capture or encoder surface shows up.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ash::vk;

use crate::dmabuf::{drm, DmaBuf, Plane};
use crate::{Color, Matrix};

const SPIRV: &[u8] = include_bytes!("compute.spv");
const DMA_BUF: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;

/// What the shader reads per blit, laid out as its push constants.
#[repr(C)]
#[derive(Clone, Copy)]
struct Push {
	source_size: [u32; 2],
	target_size: [u32; 2],
	source_planes: [u32; 4],
	target_planes: [u32; 4],
	to_yuv: [[f32; 4]; 3],
	shifts: [u32; 4],
}

/// The weights that turn RGB into the Y, U and V of `color`, each with its offset.
fn to_yuv(color: Color) -> [[f32; 4]; 3] {
	let (r, b) = match color.matrix {
		Matrix::Bt601 => (0.299, 0.114),
		Matrix::Bt709 => (0.2126, 0.0722),
	};
	let g = 1.0 - r - b;
	let (luma, black, chroma) = match color.full_range {
		true => (1.0, 0.0, 1.0),
		false => (219.0 / 255.0, 16.0 / 255.0, 224.0 / 255.0),
	};
	let (u, v) = (chroma / (2.0 * (1.0 - b)), chroma / (2.0 * (1.0 - r)));
	let middle = 128.0 / 255.0;
	[
		[r * luma, g * luma, b * luma, black],
		[-r * u, -g * u, (1.0 - b) * u, middle],
		[(1.0 - r) * v, -g * v, -b * v, middle],
	]
}

/// The bit positions of R, G and B in a pixel of `format`, or zeros for NV12.
fn shifts(format: u32) -> Option<[u32; 4]> {
	Some(match format {
		drm::NV12 => [0; 4],
		drm::XRGB8888 | drm::ARGB8888 => [16, 8, 0, 0],
		drm::XBGR8888 | drm::ABGR8888 => [0, 8, 16, 0],
		drm::BGRX8888 | drm::BGRA8888 => [8, 16, 24, 0],
		_ => return None,
	})
}

/// Describes the blit, or returns `None` for one this shader does not do.
fn plan(source: &DmaBuf, target: &DmaBuf, source_color: Option<Color>, target_color: Option<Color>) -> Option<Push> {
	let shifts = shifts(source.drm_format)?;
	let nv12 = source.drm_format == drm::NV12;
	let to_yuv = match (nv12, target_color) {
		(false, color) => to_yuv(color?),
		// YUV samples are scaled as they are, so the space has to stay.
		(true, color) if source_color.is_none() || color.is_none() || source_color == color => [[0.0; 4]; 3],
		_ => return None,
	};
	let planes = |buffer: &DmaBuf| {
		let first = buffer.planes.first()?;
		let (second, row, rows) = match buffer.drm_format == drm::NV12 {
			// A row of 4:2:0 chroma pairs is as long as one of luma, rounded up to a pair.
			true => (
				buffer.planes.get(1)?,
				buffer.width.next_multiple_of(2),
				buffer.height.div_ceil(2),
			),
			false => (first, buffer.width.checked_mul(4)?, buffer.height),
		};
		// Nothing stops the shader at the end of the buffer, and it addresses whole words.
		let size = u64::from(crate::dmabuf::buffer_size(&buffer.fd));
		let fits = |plane: &Plane, rows: u32| {
			let row = row.next_multiple_of(4);
			plane.pitch >= row
				&& u64::from(plane.offset) + u64::from(plane.pitch) * u64::from(rows.max(1) - 1) + u64::from(row)
					<= size
		};
		let planes = [first.offset, first.pitch, second.offset, second.pitch];
		(planes.iter().all(|value| value.is_multiple_of(4)) && fits(first, buffer.height) && fits(second, rows))
			.then_some(planes)
	};
	if target.drm_format != drm::NV12 || source.modifier != 0 || target.modifier != 0 {
		return None;
	}
	Some(Push {
		source_size: [source.width, source.height],
		target_size: [target.width, target.height],
		source_planes: planes(source)?,
		target_planes: planes(target)?,
		to_yuv,
		shifts,
	})
}

/// One GPU's compute queue and pipeline, opened once per process and never closed.
struct Gpu {
	device: ash::Device,
	memory_fd: ash::khr::external_memory_fd::Device,
	family: u32,
	queue: Mutex<vk::Queue>,
	set_layout: vk::DescriptorSetLayout,
	layout: vk::PipelineLayout,
	pipeline: vk::Pipeline,
	/// Keeps the loader open under `device`.
	_instance: ash::Instance,
	_entry: ash::Entry,
}

/// Why a GPU can never do this work, as opposed to a failure to open it that may pass.
#[derive(Debug)]
struct Unfit(String);

impl std::fmt::Display for Unfit {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(&self.0)
	}
}

impl std::error::Error for Unfit {}

/// The GPUs opened so far by device number, `None` for one that cannot do this work.
static GPUS: Mutex<Option<HashMap<u64, Option<Arc<Gpu>>>>> = Mutex::new(None);

/// Returns the GPU behind the render node `file`, or `None` when it cannot do this work.
fn gpu(file: &std::fs::File) -> Option<Arc<Gpu>> {
	let node = file.metadata().ok()?.rdev();
	let mut gpus = lock(&GPUS);
	let gpus = gpus.get_or_insert_default();
	if let Some(open) = gpus.get(&node) {
		return open.clone();
	}
	let open = match Gpu::open(node) {
		Ok(gpu) => {
			tracing::info!("scaling on a compute queue of its own");
			Some(Arc::new(gpu))
		}
		Err(err) => {
			tracing::debug!("scaling stays with the VA-API video processor: {err:#}");
			// Only a new encoder asks, so one that failed to open is tried again by the next.
			if !err.is::<Unfit>() {
				return None;
			}
			None
		}
	};
	gpus.insert(node, open.clone());
	open
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
	mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Gpu {
	fn open(node: u64) -> anyhow::Result<Self> {
		// Safe because the loader is the system's Vulkan loader, and it stays open in `_entry`.
		let entry = unsafe { ash::Entry::load() }?;
		let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
		// Safe because every create info outlives its call.
		let instance =
			unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None) }?;
		match Self::on(&instance, node) {
			// A failure in here leaks the device, so the loader has to stay open under it.
			Ok((device, family)) => Self::with(entry.clone(), instance, device, family).map_err(|err| {
				std::mem::forget(entry);
				match err.downcast_ref::<vk::Result>() {
					// A reset or a full card passes; anything else the driver will refuse again.
					Some(&vk::Result::ERROR_DEVICE_LOST)
					| Some(&vk::Result::ERROR_OUT_OF_HOST_MEMORY)
					| Some(&vk::Result::ERROR_OUT_OF_DEVICE_MEMORY) => err,
					_ => Unfit(format!("{err:#}")).into(),
				}
			}),
			Err(err) => {
				// Safe because nothing made from the instance is left.
				unsafe { instance.destroy_instance(None) };
				Err(err)
			}
		}
	}

	/// Opens the device behind `node` with one compute-only queue.
	fn on(instance: &ash::Instance, node: u64) -> anyhow::Result<(ash::Device, u32)> {
		let extensions = [
			ash::khr::external_memory_fd::NAME.as_ptr(),
			ash::ext::external_memory_dma_buf::NAME.as_ptr(),
			ash::ext::queue_family_foreign::NAME.as_ptr(),
		];
		// Safe because the handles come from this instance and every struct outlives its call.
		unsafe {
			for physical in instance.enumerate_physical_devices()? {
				let mut render = vk::PhysicalDeviceDrmPropertiesEXT::default();
				let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut render);
				instance.get_physical_device_properties2(physical, &mut properties);
				if properties.properties.api_version < vk::API_VERSION_1_1
					|| render.has_render == 0
					|| (render.render_major as u32, render.render_minor as u32) != device_number(node)
				{
					continue;
				}
				let family = instance
					.get_physical_device_queue_family_properties(physical)
					.iter()
					.position(|family| {
						family.queue_flags.contains(vk::QueueFlags::COMPUTE)
							&& !family.queue_flags.contains(vk::QueueFlags::GRAPHICS)
					})
					.ok_or_else(|| Unfit("the GPU has no compute-only queue".into()))?
					as u32;
				let queues = [vk::DeviceQueueCreateInfo::default()
					.queue_family_index(family)
					.queue_priorities(&[1.0])];
				let info = vk::DeviceCreateInfo::default()
					.queue_create_infos(&queues)
					.enabled_extension_names(&extensions);
				return match instance.create_device(physical, &info, None) {
					Ok(device) => Ok((device, family)),
					Err(err @ (vk::Result::ERROR_EXTENSION_NOT_PRESENT | vk::Result::ERROR_FEATURE_NOT_PRESENT)) => {
						Err(Unfit(format!("the GPU cannot share DMA-BUFs: {err}")).into())
					}
					Err(err) => Err(err.into()),
				};
			}
		}
		anyhow::bail!("no Vulkan device on this render node")
	}

	/// Builds the pipeline. A failure here leaks the device: once per process, or once
	/// per new encoder for as long as a reset or a full card lasts.
	fn with(entry: ash::Entry, instance: ash::Instance, device: ash::Device, family: u32) -> anyhow::Result<Self> {
		let bindings = [0, 1].map(|binding| {
			vk::DescriptorSetLayoutBinding::default()
				.binding(binding)
				.descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
				.descriptor_count(1)
				.stage_flags(vk::ShaderStageFlags::COMPUTE)
		});
		let ranges = [vk::PushConstantRange::default()
			.stage_flags(vk::ShaderStageFlags::COMPUTE)
			.size(size_of::<Push>() as u32)];
		let code = ash::util::read_spv(&mut std::io::Cursor::new(SPIRV))?;
		// Safe because every handle comes from `device` and every struct outlives its call.
		unsafe {
			let queue = device.get_device_queue(family, 0);
			let set_layout = device.create_descriptor_set_layout(
				&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
				None,
			)?;
			let layout = device.create_pipeline_layout(
				&vk::PipelineLayoutCreateInfo::default()
					.set_layouts(&[set_layout])
					.push_constant_ranges(&ranges),
				None,
			)?;
			let module = device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)?;
			let stage = vk::PipelineShaderStageCreateInfo::default()
				.stage(vk::ShaderStageFlags::COMPUTE)
				.module(module)
				.name(c"main");
			let info = [vk::ComputePipelineCreateInfo::default().stage(stage).layout(layout)];
			let pipeline = device
				.create_compute_pipelines(vk::PipelineCache::null(), &info, None)
				.map_err(|(_, err)| err)?[0];
			device.destroy_shader_module(module, None);
			Ok(Self {
				memory_fd: ash::khr::external_memory_fd::Device::new(&instance, &device),
				device,
				family,
				queue: Mutex::new(queue),
				set_layout,
				layout,
				pipeline,
				_instance: instance,
				_entry: entry,
			})
		}
	}

	/// Imports `buffer` as a storage buffer, copying nothing.
	fn import(&self, buffer: &DmaBuf) -> anyhow::Result<Imported<'_>> {
		let size = u64::from(crate::dmabuf::buffer_size(&buffer.fd));
		if size == 0 {
			anyhow::bail!("a DMA-BUF of unknown size");
		}
		let mut external = vk::ExternalMemoryBufferCreateInfo::default().handle_types(DMA_BUF);
		let info = vk::BufferCreateInfo::default()
			.size(size)
			.usage(vk::BufferUsageFlags::STORAGE_BUFFER)
			.push_next(&mut external);
		// Safe because every handle comes from this device, every struct outlives its
		// call, and `imported` frees what was made on every way out.
		unsafe {
			let mut imported = Imported {
				device: &self.device,
				buffer: self.device.create_buffer(&info, None)?,
				memory: vk::DeviceMemory::null(),
			};
			let needs = self.device.get_buffer_memory_requirements(imported.buffer);
			let mut allowed = vk::MemoryFdPropertiesKHR::default();
			self.memory_fd
				.get_memory_fd_properties(DMA_BUF, buffer.fd.as_raw_fd(), &mut allowed)?;
			let types = needs.memory_type_bits & allowed.memory_type_bits;
			if types == 0 || needs.size > size {
				anyhow::bail!("the GPU cannot address this DMA-BUF as a buffer");
			}
			let fd = buffer.fd.try_clone()?.into_raw_fd();
			let mut import = vk::ImportMemoryFdInfoKHR::default().handle_type(DMA_BUF).fd(fd);
			let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(imported.buffer);
			let info = vk::MemoryAllocateInfo::default()
				.allocation_size(size)
				.memory_type_index(types.trailing_zeros())
				.push_next(&mut import)
				.push_next(&mut dedicated);
			imported.memory = match self.device.allocate_memory(&info, None) {
				Ok(memory) => memory,
				Err(err) => {
					// Vulkan takes the descriptor only when the import succeeds.
					drop(<std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd));
					return Err(err.into());
				}
			};
			self.device.bind_buffer_memory(imported.buffer, imported.memory, 0)?;
			Ok(imported)
		}
	}
}

/// Splits a device number the way `major(3)` and `minor(3)` do.
fn device_number(node: u64) -> (u32, u32) {
	let major = ((node >> 8) & 0xfff) | ((node >> 32) & !0xfff);
	let minor = (node & 0xff) | ((node >> 12) & !0xff);
	(major as u32, minor as u32)
}

struct Imported<'a> {
	device: &'a ash::Device,
	buffer: vk::Buffer,
	memory: vk::DeviceMemory,
}

impl Drop for Imported<'_> {
	fn drop(&mut self) {
		// Safe because the blit that used them has finished, and Vulkan ignores a null handle.
		unsafe {
			self.device.destroy_buffer(self.buffer, None);
			self.device.free_memory(self.memory, None);
		}
	}
}

/// One processor's blits: a command buffer and a fence, one blit at a time.
pub(crate) struct Compute {
	gpu: Arc<Gpu>,
	commands: vk::CommandPool,
	command: vk::CommandBuffer,
	descriptors: vk::DescriptorPool,
	set: vk::DescriptorSet,
	fence: vk::Fence,
}

impl Compute {
	/// Opens the compute queue of the render node `file`, or returns `None` when it has none to use.
	pub(crate) fn open(file: &std::fs::File) -> Option<Self> {
		let gpu = gpu(file)?;
		let mut compute = Self {
			gpu,
			commands: vk::CommandPool::null(),
			command: vk::CommandBuffer::null(),
			descriptors: vk::DescriptorPool::null(),
			set: vk::DescriptorSet::null(),
			fence: vk::Fence::null(),
		};
		match compute.allocate() {
			Ok(()) => Some(compute),
			Err(err) => {
				tracing::warn!("no compute blits: {err}");
				None
			}
		}
	}

	fn allocate(&mut self) -> Result<(), vk::Result> {
		let device = &self.gpu.device;
		let sizes = [vk::DescriptorPoolSize::default()
			.ty(vk::DescriptorType::STORAGE_BUFFER)
			.descriptor_count(2)];
		// Safe because every handle comes from this device and every struct outlives its call.
		unsafe {
			self.commands = device.create_command_pool(
				&vk::CommandPoolCreateInfo::default()
					.queue_family_index(self.gpu.family)
					.flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
				None,
			)?;
			self.command = device.allocate_command_buffers(
				&vk::CommandBufferAllocateInfo::default()
					.command_pool(self.commands)
					.command_buffer_count(1),
			)?[0];
			self.descriptors = device.create_descriptor_pool(
				&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes),
				None,
			)?;
			self.set = device.allocate_descriptor_sets(
				&vk::DescriptorSetAllocateInfo::default()
					.descriptor_pool(self.descriptors)
					.set_layouts(&[self.gpu.set_layout]),
			)?[0];
			self.fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
		}
		Ok(())
	}

	/// Scales `source` into the NV12 `target` and waits for it, or returns `false` for a blit it does not do.
	pub(crate) fn blit(
		&mut self,
		source: &DmaBuf,
		target: &DmaBuf,
		source_color: Option<Color>,
		target_color: Option<Color>,
	) -> anyhow::Result<bool> {
		// The target is the encoder's own surface and keeps its layout: an error turns
		// this path off, where a refusal would export the surface again every frame.
		if target.modifier != 0 {
			anyhow::bail!("a tiled encoder surface");
		}
		let Some(push) = plan(source, target, source_color, target_color) else {
			return Ok(false);
		};
		let gpu = &*self.gpu;
		let device = &gpu.device;
		let buffers = [gpu.import(source)?, gpu.import(target)?];
		let infos = buffers.each_ref().map(|imported| {
			[vk::DescriptorBufferInfo::default()
				.buffer(imported.buffer)
				.range(vk::WHOLE_SIZE)]
		});
		let writes = [0, 1].map(|binding| {
			vk::WriteDescriptorSet::default()
				.dst_set(self.set)
				.dst_binding(binding as u32)
				.descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
				.buffer_info(&infos[binding])
		});
		// The buffers belong to PipeWire and VA-API outside of this blit.
		let owned = |imported: &Imported, from, to, read, write| {
			vk::BufferMemoryBarrier::default()
				.buffer(imported.buffer)
				.size(vk::WHOLE_SIZE)
				.src_queue_family_index(from)
				.dst_queue_family_index(to)
				.src_access_mask(read)
				.dst_access_mask(write)
		};
		let (foreign, none) = (vk::QUEUE_FAMILY_FOREIGN_EXT, vk::AccessFlags::empty());
		let acquire = [
			owned(&buffers[0], foreign, gpu.family, none, vk::AccessFlags::SHADER_READ),
			owned(&buffers[1], foreign, gpu.family, none, vk::AccessFlags::SHADER_WRITE),
		];
		let release = [
			owned(&buffers[0], gpu.family, foreign, none, none),
			owned(&buffers[1], gpu.family, foreign, vk::AccessFlags::SHADER_WRITE, none),
		];
		// Safe because `Push` is plain 32-bit values with no padding.
		let bytes = unsafe { std::slice::from_raw_parts((&raw const push).cast::<u8>(), size_of::<Push>()) };
		let (shader, top, bottom) = (
			vk::PipelineStageFlags::COMPUTE_SHADER,
			vk::PipelineStageFlags::TOP_OF_PIPE,
			vk::PipelineStageFlags::BOTTOM_OF_PIPE,
		);
		let whole = vk::DependencyFlags::empty();
		let begin = vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
		// Safe because the last blit has finished, so the set, the command buffer and
		// the fence are idle, and the buffers outlive the wait at the end.
		unsafe {
			device.update_descriptor_sets(&writes, &[]);
			device.begin_command_buffer(self.command, &begin)?;
			device.cmd_pipeline_barrier(self.command, top, shader, whole, &[], &acquire, &[]);
			device.cmd_bind_pipeline(self.command, vk::PipelineBindPoint::COMPUTE, gpu.pipeline);
			device.cmd_bind_descriptor_sets(
				self.command,
				vk::PipelineBindPoint::COMPUTE,
				gpu.layout,
				0,
				&[self.set],
				&[],
			);
			device.cmd_push_constants(self.command, gpu.layout, vk::ShaderStageFlags::COMPUTE, 0, bytes);
			// Workgroups of 8x8 invocations, each writing 8 rows of 4x2 pixels.
			device.cmd_dispatch(self.command, target.width.div_ceil(32), target.height.div_ceil(128), 1);
			device.cmd_pipeline_barrier(self.command, shader, bottom, whole, &[], &release, &[]);
			device.end_command_buffer(self.command)?;
			device.reset_fences(&[self.fence])?;
			let commands = [self.command];
			let submit = [vk::SubmitInfo::default().command_buffers(&commands)];
			// Its own statement, so the queue is unlocked again before the error path takes it.
			let submitted = device.queue_submit(*lock(&gpu.queue), &submit, self.fence);
			if let Err(err) = submitted.and_then(|()| device.wait_for_fences(&[self.fence], true, u64::MAX)) {
				// The next encoder opens the GPU again, which works once a reset is over.
				if let Some(gpus) = lock(&GPUS).as_mut() {
					gpus.retain(|_, open| !open.as_ref().is_some_and(|open| Arc::ptr_eq(open, &self.gpu)));
				}
				// Nothing below may be freed while the GPU still reads it; a lost device returns at once.
				// Waiting for the device counts as using its queues, so nothing may submit meanwhile.
				let _queue = lock(&gpu.queue);
				let _ = device.device_wait_idle();
				return Err(err.into());
			}
		}
		Ok(true)
	}
}

impl Drop for Compute {
	fn drop(&mut self) {
		let device = &self.gpu.device;
		// Safe because every blit waits for itself, and Vulkan ignores a null handle.
		unsafe {
			device.destroy_fence(self.fence, None);
			device.destroy_descriptor_pool(self.descriptors, None);
			device.destroy_command_pool(self.commands, None);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A `size`-byte file stands in for the DMA-BUF, whose size is all `plan` reads of it.
	fn buffer(drm_format: u32, (width, height): (u32, u32), planes: &[(u32, u32)], size: u64) -> DmaBuf {
		let path = crate::testing::temp_path(crate::Codec::H264);
		let file = std::fs::File::options()
			.read(true)
			.write(true)
			.create(true)
			.truncate(true)
			.open(&path)
			.expect("create");
		std::fs::remove_file(&path).expect("unlink");
		file.set_len(size).expect("size");
		DmaBuf {
			drm_format,
			modifier: 0,
			width,
			height,
			planes: planes.iter().map(|&(offset, pitch)| Plane { offset, pitch }).collect(),
			fd: file.into(),
			color: None,
		}
	}

	/// The shader has no bounds of its own, so a buffer too short for its layout never reaches it.
	#[test]
	fn a_layout_past_the_end_of_its_buffer_is_refused() {
		let target = || buffer(drm::NV12, (854, 480), &[(0, 1024), (1024 * 480, 1024)], 1024 * 720);
		let rgb = |pitch, size| buffer(drm::XRGB8888, (1366, 768), &[(0, pitch)], size);
		let planned = |source: &DmaBuf, target: &DmaBuf| plan(source, target, None, Some(Color::BT709)).is_some();

		assert!(planned(&rgb(5464, 5464 * 768), &target()));
		assert!(!planned(&rgb(5464, 5464 * 768 - 4), &target()), "one pixel short");
		assert!(!planned(&rgb(5460, 5464 * 768), &target()), "a pitch under a row");
		let short = buffer(drm::NV12, (854, 480), &[(0, 1024), (1024 * 480, 1024)], 1024 * 719);
		assert!(!planned(&rgb(5464, 5464 * 768), &short), "chroma past the end");
		let mut tiled = rgb(5464, 5464 * 768);
		tiled.modifier = 1;
		assert!(!planned(&tiled, &target()), "a tiled buffer");
	}

	#[test]
	fn the_yuv_weights_follow_the_matrix_and_the_range() {
		let code = |color: Color, [r, g, b]: [f32; 3]| {
			to_yuv(color).map(|row| ((row[0] * r + row[1] * g + row[2] * b + row[3]) * 255.0).round() as u8)
		};
		let (red, blue) = ([1.0, 0.0, 0.0], [0.0, 0.0, 1.0]);
		assert_eq!(code(Color::BT709, [0.0; 3]), [16, 128, 128]);
		assert_eq!(code(Color::BT709, [1.0; 3]), [235, 128, 128]);
		assert_eq!(code(Color::BT709, red), [63, 102, 240]);
		assert_eq!(code(Color::BT709, blue), [32, 240, 118]);
		assert_eq!(code(Color::BT601, red), [81, 90, 240]);
		assert_eq!(code(Color::BT601, blue), [41, 240, 110]);
		let full = Color {
			full_range: true,
			..Color::BT709
		};
		assert_eq!(code(full, [0.0; 3]), [0, 128, 128]);
		assert_eq!(code(full, [1.0; 3]), [255, 128, 128]);
	}

	/// The shader reads a pixel as a little-endian word, so the shifts follow the byte order.
	#[test]
	fn the_shifts_find_red_green_and_blue_in_every_byte_order() {
		let (r, g, b, x) = (1u8, 2, 3, 4);
		for (formats, bytes) in [
			([drm::XRGB8888, drm::ARGB8888], [b, g, r, x]),
			([drm::XBGR8888, drm::ABGR8888], [r, g, b, x]),
			([drm::BGRX8888, drm::BGRA8888], [x, r, g, b]),
		] {
			for format in formats {
				let word = u32::from_le_bytes(bytes);
				let shifts = shifts(format).expect("a packed RGB format");
				let read = [0, 1, 2].map(|channel| (word >> shifts[channel]) as u8);
				assert_eq!(read, [r, g, b], "{format:#010x}");
			}
		}
		assert_eq!(shifts(drm::NV12), Some([0; 4]));
	}

	/// A GPU that failed to open may open later, unlike one that cannot do the work.
	#[test]
	fn a_failure_to_open_is_not_remembered() {
		let file = std::fs::File::open("/dev/null").expect("open");
		assert!(gpu(&file).is_none());
		let node = file.metadata().expect("stat").rdev();
		assert!(!lock(&GPUS).as_ref().expect("asked above").contains_key(&node));
	}

	/// The target is the encoder's own surface, so its layout will not change; the source's may.
	#[test]
	#[ignore = "requires a VA-API render node"]
	fn a_tiled_target_is_an_error_and_a_tiled_source_a_refusal() {
		let display = crate::testing::display();
		let Some(mut compute) = Compute::open(display.node()) else {
			return;
		};
		let nv12 = || buffer(drm::NV12, (64, 64), &[(0, 64), (64 * 64, 64)], 64 * 96);
		let tiled = || {
			let mut buffer = nv12();
			buffer.modifier = 1;
			buffer
		};
		assert!(!compute.blit(&tiled(), &nv12(), None, None).expect("a refusal"));
		assert!(compute.blit(&nv12(), &tiled(), None, None).is_err());
	}
}
