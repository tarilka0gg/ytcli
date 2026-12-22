/*
 * yt-gpu: decodes a video on the integrated GPU, scales it there and draws
 * underlay's mini letters there too (letters.comp), straight into memory yt
 * shares with the terminal. The processor only passes the stream along:
 * 3 % of a core at 1840x1040 and 60 fps, where ffmpeg and yt took 24 %.
 * The pictures are the same bytes as underlay's own (src/fused.rs).
 *
 * yt starts it (src/player.rs) and does without it when it is not there or
 * fails. For each picture it writes the buffer's number (u32) and its time
 * in seconds (f64) to stdout; yt writes a byte, the number, to stdin when
 * the buffer may be drawn again. It ends when either is closed.
 *
 * Exit status: 3 the GPU cannot, 4 the stream cannot be read or ends early.
 */
#define _GNU_SOURCE
#include <vulkan/vulkan.h>
#include <libavcodec/avcodec.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavformat/avformat.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_drm.h>
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>

#define SLOTS 16
#define TONES 512
#define FAIL(code, ...) do { \
	fprintf(stderr, "yt-gpu: " __VA_ARGS__); fputc('\n', stderr); exit(code); } while (0)
#define VK(call) do { \
	VkResult r_ = (call); \
	if (r_ != VK_SUCCESS) FAIL(3, "%s: %d", #call, (int)r_); } while (0)

static const uint32_t shader[] =
#include "letters.inc"
;

/* what the shader is told, as its push constants */
typedef struct {
	int32_t w, h, left, top, width, bands, cell_w, cell_h, samples;
	/* in pixels: from row to row, before the first, before the samples */
	int32_t stride, origin, area;
} Letters;

typedef struct {
	VkImage image;
	VkDeviceMemory mem;
	VkImageView view;
} Plane;

static VkPhysicalDevice phys;
static VkDevice dev;
static VkQueue queue;
static VkPhysicalDeviceMemoryProperties memtypes;
static PFN_vkGetMemoryFdPropertiesKHR fd_properties;
static PFN_vkGetMemoryHostPointerPropertiesEXT host_properties;
static VkSampler sampler;
static VkPipelineLayout layout;
static VkPipeline pipeline;
static VkDescriptorSet set;
static VkCommandBuffer cmd;
static VkFence fence;
static VkBuffer table, slot[SLOTS];

static uint32_t
memtype(uint32_t bits, VkMemoryPropertyFlags want)
{
	uint32_t i;

	for (i = 0; i < memtypes.memoryTypeCount; i++)
		if (bits >> i & 1 && (memtypes.memoryTypes[i].propertyFlags & want) == want)
			return i;
	FAIL(3, "no fitting memory");
}

/* The Vulkan device of the render node the video is decoded on. */
static void
open_device(const char *node)
{
	static const char *ext[] = {
		VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME,
		VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME,
		VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME,
		VK_EXT_EXTERNAL_MEMORY_HOST_EXTENSION_NAME,
		VK_EXT_QUEUE_FAMILY_FOREIGN_EXTENSION_NAME,
	};
	VkApplicationInfo app = { VK_STRUCTURE_TYPE_APPLICATION_INFO, .apiVersion = VK_API_VERSION_1_2 };
	VkInstanceCreateInfo ici = { VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app };
	VkInstance inst;
	VkPhysicalDevice all[8];
	VkQueueFamilyProperties fam[16];
	uint32_t n = 8, i, family;
	float prio = 1;
	struct stat st;

	if (stat(node, &st) < 0)
		FAIL(3, "%s: %s", node, strerror(errno));
	VK(vkCreateInstance(&ici, NULL, &inst));
	if (vkEnumeratePhysicalDevices(inst, &n, all) < 0)
		n = 0;
	for (i = 0; i < n && !phys; i++) {
		VkPhysicalDeviceDrmPropertiesEXT drm = { VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT };
		VkPhysicalDeviceProperties2 p = { VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, &drm };

		vkGetPhysicalDeviceProperties2(all[i], &p);
		if (drm.hasRender && drm.renderMajor == major(st.st_rdev) &&
		    drm.renderMinor == minor(st.st_rdev))
			phys = all[i];
	}
	if (!phys)
		FAIL(3, "no Vulkan driver for %s", node);
	vkGetPhysicalDeviceMemoryProperties(phys, &memtypes);
	n = 16;
	vkGetPhysicalDeviceQueueFamilyProperties(phys, &n, fam);
	for (family = 0; family < n && !(fam[family].queueFlags & VK_QUEUE_COMPUTE_BIT); family++)
		;
	if (family == n)
		FAIL(3, "no compute queue");

	VkDeviceQueueCreateInfo qci = { VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
		.queueFamilyIndex = family, .queueCount = 1, .pQueuePriorities = &prio };
	VkDeviceCreateInfo dci = { VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
		.queueCreateInfoCount = 1, .pQueueCreateInfos = &qci,
		.enabledExtensionCount = sizeof(ext) / sizeof(*ext), .ppEnabledExtensionNames = ext };
	VK(vkCreateDevice(phys, &dci, NULL, &dev));
	vkGetDeviceQueue(dev, family, 0, &queue);
	fd_properties = (void *)vkGetDeviceProcAddr(dev, "vkGetMemoryFdPropertiesKHR");
	host_properties = (void *)vkGetDeviceProcAddr(dev, "vkGetMemoryHostPointerPropertiesEXT");

	VkCommandPoolCreateInfo cpi = { VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
		.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT, .queueFamilyIndex = family };
	VkCommandPool pool;
	VK(vkCreateCommandPool(dev, &cpi, NULL, &pool));
	VkCommandBufferAllocateInfo cai = { VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
		.commandPool = pool, .commandBufferCount = 1 };
	VK(vkAllocateCommandBuffers(dev, &cai, &cmd));
	VkFenceCreateInfo fci = { VK_STRUCTURE_TYPE_FENCE_CREATE_INFO };
	VK(vkCreateFence(dev, &fci, NULL, &fence));
}

/* Memory of this process as a buffer of the GPU's: whole pages. */
static VkBuffer
host_buffer(void *p, size_t len)
{
	const VkExternalMemoryHandleTypeFlagBits type = VK_EXTERNAL_MEMORY_HANDLE_TYPE_HOST_ALLOCATION_BIT_EXT;
	VkMemoryHostPointerPropertiesEXT hp = { VK_STRUCTURE_TYPE_MEMORY_HOST_POINTER_PROPERTIES_EXT };
	VkExternalMemoryBufferCreateInfo ext = { VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO,
		.handleTypes = type };
	VkBufferCreateInfo bci = { VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, &ext, .size = len,
		.usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT };
	VkImportMemoryHostPointerInfoEXT imp = { VK_STRUCTURE_TYPE_IMPORT_MEMORY_HOST_POINTER_INFO_EXT,
		.handleType = type, .pHostPointer = p };
	VkMemoryAllocateInfo mai = { VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, &imp, .allocationSize = len };
	VkMemoryRequirements req;
	VkDeviceMemory mem;
	VkBuffer b;

	VK(host_properties(dev, type, p, &hp));
	VK(vkCreateBuffer(dev, &bci, NULL, &b));
	vkGetBufferMemoryRequirements(dev, b, &req);
	/* coherent: the terminal reads it with no word from us */
	mai.memoryTypeIndex = memtype(req.memoryTypeBits & hp.memoryTypeBits,
			VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
	VK(vkAllocateMemory(dev, &mai, NULL, &mem));
	VK(vkBindBufferMemory(dev, b, mem, 0));
	return b;
}

/* n bytes of hex digits, a word each */
static void
unhex(int32_t *to, const char *s, size_t n)
{
	unsigned v;

	if (strlen(s) != 2 * n)
		FAIL(3, "a table of the wrong size");
	for (; n--; s += 2) {
		if (sscanf(s, "%2x", &v) != 1)
			FAIL(3, "a table");
		*to++ = v;
	}
}

/* What underlay's tables hold (sample.rs), the letters' colours and ink. */
static void
make_table(const char *tone, const char *ink, size_t inks)
{
	size_t len = ((1280 + TONES + inks) * 4 + 4095) & ~(size_t)4095;
	int32_t *t = mmap(NULL, len, PROT_READ | PROT_WRITE,
			MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	int i;

	if (t == MAP_FAILED)
		FAIL(3, "memory: %s", strerror(errno));
	for (i = 0; i < 256; i++) {
		float c = (i - 128) * (255.0f / 224.0f);

		t[i] = lroundf((i - 16.0f) * ((255.0f / 219.0f) * 65536.0f));
		t[256 + i] = lroundf(c * (1.5748f * 65536.0f));
		t[512 + i] = lroundf(c * (-0.1873f * 65536.0f));
		t[768 + i] = lroundf(c * (-0.4681f * 65536.0f));
		t[1024 + i] = lroundf(c * (1.8556f * 65536.0f));
	}
	unhex(t + 1280, tone, TONES - 1);
	unhex(t + 1280 + TONES, ink, inks);
	table = host_buffer(t, len);
}

static void
make_pipeline(void)
{
	VkDescriptorSetLayoutBinding bind[4];
	VkDescriptorPoolSize sizes[2] = {
		{ VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, 2 },
		{ VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, 2 },
	};
	VkSamplerCreateInfo sci = { VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO };
	VkDescriptorSetLayout dsl;
	VkDescriptorPool pool;
	VkShaderModule mod;
	int i;

	for (i = 0; i < 4; i++)
		bind[i] = (VkDescriptorSetLayoutBinding){ i, sizes[i / 2].type, 1, VK_SHADER_STAGE_COMPUTE_BIT, NULL };
	VK(vkCreateSampler(dev, &sci, NULL, &sampler));
	VkDescriptorSetLayoutCreateInfo dli = { VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
		.bindingCount = 4, .pBindings = bind };
	VK(vkCreateDescriptorSetLayout(dev, &dli, NULL, &dsl));
	VkPushConstantRange push = { VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(Letters) };
	VkPipelineLayoutCreateInfo pli = { VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
		.setLayoutCount = 1, .pSetLayouts = &dsl,
		.pushConstantRangeCount = 1, .pPushConstantRanges = &push };
	VK(vkCreatePipelineLayout(dev, &pli, NULL, &layout));
	VkShaderModuleCreateInfo smi = { VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
		.codeSize = sizeof(shader), .pCode = shader };
	VK(vkCreateShaderModule(dev, &smi, NULL, &mod));
	VkComputePipelineCreateInfo cpi = { VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
		.stage = { VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
			.stage = VK_SHADER_STAGE_COMPUTE_BIT, .module = mod, .pName = "main" },
		.layout = layout };
	VK(vkCreateComputePipelines(dev, VK_NULL_HANDLE, 1, &cpi, NULL, &pipeline));
	VkDescriptorPoolCreateInfo dpi = { VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
		.maxSets = 1, .poolSizeCount = 2, .pPoolSizes = sizes };
	VK(vkCreateDescriptorPool(dev, &dpi, NULL, &pool));
	VkDescriptorSetAllocateInfo dsi = { VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
		.descriptorPool = pool, .descriptorSetCount = 1, .pSetLayouts = &dsl };
	VK(vkAllocateDescriptorSets(dev, &dsi, &set));
}

/* A plane of a decoded picture, where the decoder left it. */
static Plane
import_plane(const AVDRMFrameDescriptor *d, int i, int w, int h)
{
	const VkExternalMemoryHandleTypeFlagBits type = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
	const AVDRMPlaneDescriptor *p = d->nb_layers > 1 ? &d->layers[i].planes[0] : &d->layers[0].planes[i];
	const AVDRMObjectDescriptor *o = &d->objects[p->object_index];
	const VkFormat format = i ? VK_FORMAT_R8G8_UNORM : VK_FORMAT_R8_UNORM;
	VkSubresourceLayout sub = { .offset = p->offset, .rowPitch = p->pitch };
	VkImageDrmFormatModifierExplicitCreateInfoEXT mod = {
		VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
		.drmFormatModifier = o->format_modifier,
		.drmFormatModifierPlaneCount = 1, .pPlaneLayouts = &sub };
	VkExternalMemoryImageCreateInfo ext = { VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
		&mod, type };
	VkImageCreateInfo ici = { VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO, &ext,
		.imageType = VK_IMAGE_TYPE_2D, .format = format, .extent = { w, h, 1 },
		.mipLevels = 1, .arrayLayers = 1, .samples = VK_SAMPLE_COUNT_1_BIT,
		.tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
		.usage = VK_IMAGE_USAGE_SAMPLED_BIT };
	VkMemoryFdPropertiesKHR fp = { VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR };
	VkMemoryRequirements req;
	Plane out;
	off_t size;
	int fd;

	VK(vkCreateImage(dev, &ici, NULL, &out.image));
	vkGetImageMemoryRequirements(dev, out.image, &req);
	VK(fd_properties(dev, type, o->fd, &fp));
	/* the memory is the GPU's to close once it is imported */
	if ((fd = fcntl(o->fd, F_DUPFD_CLOEXEC, 3)) < 0 || (size = lseek(fd, 0, SEEK_END)) <= 0)
		FAIL(3, "picture memory: %s", strerror(errno));
	VkMemoryDedicatedAllocateInfo ded = { VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
		.image = out.image };
	VkImportMemoryFdInfoKHR imp = { VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR, &ded, type, fd };
	VkMemoryAllocateInfo mai = { VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, &imp, size,
		memtype(req.memoryTypeBits & fp.memoryTypeBits, 0) };
	VK(vkAllocateMemory(dev, &mai, NULL, &out.mem));
	VK(vkBindImageMemory(dev, out.image, out.mem, 0));
	VkImageViewCreateInfo vci = { VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = out.image,
		.viewType = VK_IMAGE_VIEW_TYPE_2D, .format = format,
		.subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 } };
	VK(vkCreateImageView(dev, &vci, NULL, &out.view));
	return out;
}

/* Draws the picture's letters into buffer number `to`, and waits for that. */
static void
draw(const AVFrame *pic, const Letters *l, int to)
{
	const AVDRMFrameDescriptor *d = (const void *)pic->data[0];
	VkDescriptorImageInfo img[2];
	VkDescriptorBufferInfo buf[2] = { { slot[to], 0, VK_WHOLE_SIZE }, { table, 0, VK_WHOLE_SIZE } };
	VkWriteDescriptorSet w[4];
	VkImageMemoryBarrier take[2];
	Plane p[2];
	int i;

	for (i = 0; i < 2; i++) {
		p[i] = import_plane(d, i, (pic->width + i) >> i, (pic->height + i) >> i);
		img[i] = (VkDescriptorImageInfo){ sampler, p[i].view, VK_IMAGE_LAYOUT_GENERAL };
		take[i] = (VkImageMemoryBarrier){ VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
			.dstAccessMask = VK_ACCESS_SHADER_READ_BIT,
			.oldLayout = VK_IMAGE_LAYOUT_GENERAL, .newLayout = VK_IMAGE_LAYOUT_GENERAL,
			.srcQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT, .dstQueueFamilyIndex = 0,
			.image = p[i].image, .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 } };
	}
	for (i = 0; i < 4; i++)
		w[i] = (VkWriteDescriptorSet){ VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
			.dstSet = set, .dstBinding = i, .descriptorCount = 1,
			.descriptorType = i < 2 ? VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER
			                        : VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
			.pImageInfo = i < 2 ? &img[i] : NULL, .pBufferInfo = i < 2 ? NULL : &buf[i - 2] };
	vkUpdateDescriptorSets(dev, 4, w, 0, NULL);

	VkCommandBufferBeginInfo begin = { VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
		.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT };
	VkMemoryBarrier done = { VK_STRUCTURE_TYPE_MEMORY_BARRIER,
		.srcAccessMask = VK_ACCESS_SHADER_WRITE_BIT, .dstAccessMask = VK_ACCESS_HOST_READ_BIT };
	VkSubmitInfo submit = { VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &cmd };
	VK(vkBeginCommandBuffer(cmd, &begin));
	vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
			0, 0, NULL, 0, NULL, 2, take);
	vkCmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, pipeline);
	vkCmdBindDescriptorSets(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, layout, 0, 1, &set, 0, NULL);
	vkCmdPushConstants(cmd, layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(*l), l);
	/* a workgroup is 16 letters of 4 letter rows */
	vkCmdDispatch(cmd, (l->width / l->cell_w * 2 + 15) / 16, (2 * l->bands + 3) / 4, 1);
	vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_PIPELINE_STAGE_HOST_BIT,
			0, 1, &done, 0, NULL, 0, NULL);
	VK(vkEndCommandBuffer(cmd));
	VK(vkQueueSubmit(queue, 1, &submit, fence));
	/* one that takes seconds hangs */
	VK(vkWaitForFences(dev, 1, &fence, VK_TRUE, 4000000000ull));
	VK(vkResetFences(dev, 1, &fence));
	for (i = 0; i < 2; i++) {
		vkDestroyImageView(dev, p[i].view, NULL);
		vkDestroyImage(dev, p[i].image, NULL);
		vkFreeMemory(dev, p[i].mem, NULL);
	}
}

static enum AVPixelFormat
want_vaapi(AVCodecContext *c, const enum AVPixelFormat *f)
{
	(void)c;
	for (; *f != AV_PIX_FMT_NONE; f++)
		if (*f == AV_PIX_FMT_VAAPI)
			return *f;
	FAIL(3, "this video is not decoded by the GPU");
}

/* scale_vaapi, as yt's ffmpeg has it, for pictures like fr */
static AVFilterGraph *
make_scaler(const AVFrame *fr, AVRational base, int w, int h, AVFilterContext **in, AVFilterContext **out)
{
	AVFilterGraph *g = avfilter_graph_alloc();
	AVBufferSrcParameters *p = av_buffersrc_parameters_alloc();
	AVFilterContext *scale;
	char args[64];

	g->nb_threads = 1;
	*in = avfilter_graph_alloc_filter(g, avfilter_get_by_name("buffer"), "in");
	p->format = AV_PIX_FMT_VAAPI;
	p->width = fr->width;
	p->height = fr->height;
	p->time_base = base;
	p->hw_frames_ctx = fr->hw_frames_ctx;
	p->color_space = fr->colorspace;
	p->color_range = fr->color_range;
	snprintf(args, sizeof(args), "w=%d:h=%d:format=nv12", w, h);
	if (av_buffersrc_parameters_set(*in, p) < 0 || avfilter_init_str(*in, NULL) < 0 ||
	    avfilter_graph_create_filter(&scale, avfilter_get_by_name("scale_vaapi"), "scale", args, NULL, g) < 0 ||
	    avfilter_graph_create_filter(out, avfilter_get_by_name("buffersink"), "out", NULL, NULL, g) < 0 ||
	    avfilter_link(*in, 0, scale, 0) < 0 || avfilter_link(scale, 0, *out, 0) < 0 ||
	    avfilter_graph_config(g, NULL) < 0)
		FAIL(3, "no scaling on this GPU");
	av_free(p);
	return g;
}

/* A buffer yt has no use for any more; waits for one. */
static int
free_slot(int n)
{
	static unsigned char have[SLOTS];
	static int count, started;
	unsigned char b;
	ssize_t r;

	for (; !started && count < n; count++)
		have[count] = count;
	started = 1;
	if (count)
		return have[--count];
	while ((r = read(0, &b, 1)) < 0 && errno == EINTR)
		;
	if (r != 1)
		exit(0);
	return b < n ? b : 0;
}

static void
tell(uint32_t which, double at)
{
	unsigned char msg[12];

	memcpy(msg, &which, 4);
	memcpy(msg + 4, &at, 8);
	/* (a pipe takes 12 bytes whole or not at all) */
	if (write(1, msg, sizeof(msg)) != sizeof(msg))
		exit(0);
}

int
main(int argc, char **argv)
{
	enum { NODE = 1, URL, AT, FPS, W, H, LEFT, TOP, WIDTH, BANDS, CELL_W, CELL_H, SAMPLES,
		STRIDE, ORIGIN, AREA,
		TONE, INK,
		LIVE, REQUEST, AGENT, BUFFERS };
	AVFormatContext *f = NULL;
	AVDictionary *opts = NULL;
	AVFilterGraph *graph = NULL;
	AVFilterContext *in = NULL, *out = NULL;
	AVCodecContext *c;
	const AVCodec *codec;
	AVPacket *pkt = av_packet_alloc();
	AVFrame *fr = av_frame_alloc(), *scaled = av_frame_alloc(), *pic = av_frame_alloc();
	AVStream *s;
	Letters l;
	double at, step, t, origin = 0, next = -1;
	int n, i, r, live, drawn = 0, w = 0, h = 0, eof = 0;
	size_t len;

	if (argc <= BUFFERS || argc - BUFFERS > SLOTS)
		FAIL(3, "started by yt, not by hand");
	av_log_set_level(AV_LOG_ERROR);
	signal(SIGPIPE, SIG_DFL);
	at = atof(argv[AT]);
	step = 1 / fmax(atof(argv[FPS]), 1);
	live = atoi(argv[LIVE]);
	l = (Letters){ atoi(argv[W]), atoi(argv[H]), atoi(argv[LEFT]), atoi(argv[TOP]), atoi(argv[WIDTH]),
		atoi(argv[BANDS]), atoi(argv[CELL_W]), atoi(argv[CELL_H]), atoi(argv[SAMPLES]),
		atoi(argv[STRIDE]), atoi(argv[ORIGIN]), atoi(argv[AREA]) };
	if (l.w < 2 || l.h < 2 || l.h % 2 || l.left < 0 || l.top < 0 || l.top % 2 || l.width < 1 || l.bands < 1 ||
	    l.cell_w < 2 || l.cell_h < 2 || l.cell_w > 256 || l.cell_h > 256 || l.width % l.cell_w ||
	    l.left + l.w > l.width / l.cell_w * 2 || l.top + l.h > 4 * l.bands ||
	    l.stride < l.width || l.origin < 0 || l.origin % l.stride + l.width > l.stride ||
	    (int64_t)l.origin + (int64_t)l.stride * (l.bands * l.cell_h - 1) + l.width > l.area)
		FAIL(3, "a layout it does not draw");

	open_device(argv[NODE]);
	make_table(argv[TONE], argv[INK], (size_t)l.cell_w * l.cell_h * 16);
	make_pipeline();
	n = argc - BUFFERS;
	len = ((size_t)l.area * 4 + (l.samples ? (size_t)l.w * l.h * 4 : 0) + 4095) & ~(size_t)4095;
	for (i = 0; i < n; i++) {
		struct stat st;
		int fd = open(argv[BUFFERS + i], O_RDWR | O_CLOEXEC);
		void *p;

		if (fd < 0 || fstat(fd, &st) < 0 || (size_t)st.st_size < len ||
		    (p = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0)) == MAP_FAILED)
			FAIL(3, "buffer %d: %s", i, strerror(errno));
		close(fd);
		slot[i] = host_buffer(p, len);
	}

	/* the connection as yt's ffmpeg has it (ffmpeg_input in player.rs) */
	if (!strncmp(argv[URL], "http", 4)) {
		av_dict_set(&opts, "rw_timeout", "10000000", 0);
		if (!live) {
			av_dict_set(&opts, "reconnect", "1", 0);
			av_dict_set(&opts, "reconnect_streamed", "1", 0);
			av_dict_set(&opts, "reconnect_delay_max", "4", 0);
			if (atoi(argv[REQUEST]))
				av_dict_set(&opts, "request_size", "10000000", 0);
		}
		if (*argv[AGENT])
			av_dict_set(&opts, "user_agent", argv[AGENT], 0);
	}
	if ((r = avformat_open_input(&f, argv[URL], NULL, &opts)) < 0)
		FAIL(4, "open: %s", av_err2str(r));
	av_dict_free(&opts);
	if (avformat_find_stream_info(f, NULL) < 0 ||
	    (i = av_find_best_stream(f, AVMEDIA_TYPE_VIDEO, -1, -1, &codec, 0)) < 0)
		FAIL(4, "no video in it");
	s = f->streams[i];
	for (i = 0; i < (int)f->nb_streams; i++)
		if (f->streams[i] != s)
			f->streams[i]->discard = AVDISCARD_ALL;
	/* AV1 has decoders of its own before the one that uses the GPU */
	if (s->codecpar->codec_id == AV_CODEC_ID_AV1 && avcodec_find_decoder_by_name("av1"))
		codec = avcodec_find_decoder_by_name("av1");
	if (f->start_time != AV_NOPTS_VALUE)
		origin = f->start_time / (double)AV_TIME_BASE;
	if (at > 0.05 && !live) {
		int64_t to = (int64_t)((at + origin) * AV_TIME_BASE);

		if ((r = avformat_seek_file(f, -1, INT64_MIN, to, to, 0)) < 0)
			FAIL(4, "seek: %s", av_err2str(r));
	}
	c = avcodec_alloc_context3(codec);
	if (avcodec_parameters_to_context(c, s->codecpar) < 0)
		FAIL(4, "codec");
	c->get_format = want_vaapi;
	c->thread_count = 1;
	c->pkt_timebase = s->time_base;
	if (av_hwdevice_ctx_create(&c->hw_device_ctx, AV_HWDEVICE_TYPE_VAAPI, argv[NODE], NULL, 0) < 0 ||
	    avcodec_open2(c, codec, NULL) < 0)
		FAIL(3, "no VA-API decoder");

	while (!eof) {
		if ((r = av_read_frame(f, pkt)) < 0) {
			eof = 1;
			avcodec_send_packet(c, NULL);
		} else {
			if (pkt->stream_index == s->index && avcodec_send_packet(c, pkt) == AVERROR(ENOSYS))
				FAIL(3, "this video is not decoded by the GPU");
			av_packet_unref(pkt);
		}
		while (avcodec_receive_frame(c, fr) >= 0) {
			if (fr->format != AV_PIX_FMT_VAAPI)
				FAIL(3, "this video is not decoded by the GPU");
			t = fr->best_effort_timestamp == AV_NOPTS_VALUE ? next
			    : fr->best_effort_timestamp * av_q2d(s->time_base);
			if (live) {
				/* from the first picture on, as the sound */
				if (!drawn && next < 0)
					origin = t;
				t -= origin;
			} else {
				t -= origin;
				if (t < at - 0.0005)
					continue; /* before the place asked for */
				/* a paused video shows its first picture */
				if (!drawn)
					t = at;
			}
			/* fewer pictures than the video has (on battery) */
			if (next >= 0 && t < next - 0.25 * step)
				continue;
			next = next < 0 || t > next + step ? t + step : next + step;

			if (!graph || fr->width != w || fr->height != h) {
				avfilter_graph_free(&graph);
				w = fr->width;
				h = fr->height;
				graph = make_scaler(fr, s->time_base, l.w + l.w % 2, l.h, &in, &out);
			}
			if (av_buffersrc_add_frame(in, fr) < 0 || av_buffersink_get_frame(out, scaled) < 0)
				FAIL(3, "scaling failed");
			pic->format = AV_PIX_FMT_DRM_PRIME;
			if (av_hwframe_map(pic, scaled, AV_HWFRAME_MAP_READ | AV_HWFRAME_MAP_DIRECT) < 0)
				FAIL(3, "the picture's memory is not to be had");
			i = free_slot(n);
			draw(pic, &l, i);
			tell(i, t);
			drawn++;
			av_frame_unref(pic);
			av_frame_unref(scaled);
		}
		av_frame_unref(fr);
	}
	return drawn ? 0 : 4;
}
