// Can this GPU share 16-bit single-channel pictures between Vulkan, OpenGL
// and GBM? That is what 10-bit PyroWave needs.
//
//   gcc -O1 -o r16-probe r16-probe.c -lvulkan -lEGL -lGLESv2 -lgbm && ./r16-probe
//
// It opens no window, writes no files and uses no network. It prints GPU and
// driver names and one line per test.
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES3/gl3.h>
#include <GLES2/gl2ext.h>
#include <fcntl.h>
#include <gbm.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>
#include <vulkan/vulkan.h>

#define FOURCC(a, b, c, d) ((uint32_t) (a) | (uint32_t) (b) << 8 | (uint32_t) (c) << 16 | (uint32_t) (d) << 24)
#define MOD_LINEAR 0ull
#define MOD_INVALID 0x00ffffffffffffffull
#define DMABUF VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT
#define MAX_MODS 128

typedef struct {
  const char *name;
  VkFormat vk;
  uint32_t drm;
  int channels, bytes;  // bytes per pixel
} format_t;

static const format_t R8 = {"R8", VK_FORMAT_R8_UNORM, FOURCC('R', '8', ' ', ' '), 1, 1};
static const format_t GR88 = {"GR88", VK_FORMAT_R8G8_UNORM, FOURCC('G', 'R', '8', '8'), 2, 2};
static const format_t R16 = {"R16", VK_FORMAT_R16_UNORM, FOURCC('R', '1', '6', ' '), 1, 2};
static const format_t GR1616 = {"GR1616", VK_FORMAT_R16G16_UNORM, FOURCC('G', 'R', '3', '2'), 2, 4};

static char why[256];

static int fail(const char *format, ...) {
  va_list args;
  va_start(args, format);
  vsnprintf(why, sizeof why, format, args);
  va_end(args);
  return 0;
}

// ---------------------------------------------------------------- Vulkan

typedef struct {
  VkPhysicalDevice physical;
  VkDevice device;
  VkQueue queue;
  uint32_t family;
  VkCommandPool pool;
  VkPhysicalDeviceMemoryProperties memory;
  PFN_vkGetMemoryFdKHR get_fd;
  PFN_vkGetMemoryFdPropertiesKHR fd_properties;
  PFN_vkGetImageDrmFormatModifierPropertiesEXT image_modifier;
} vk_t;

static VkInstance instance;

static int memory_type(const vk_t *v, uint32_t bits, VkMemoryPropertyFlags want) {
  for (uint32_t i = 0; i < v->memory.memoryTypeCount; ++i) {
    if ((bits & 1u << i) && (v->memory.memoryTypes[i].propertyFlags & want) == want) {
      return (int) i;
    }
  }
  return -1;
}

static int has_extension(VkPhysicalDevice physical, const char *name) {
  uint32_t n = 0;
  vkEnumerateDeviceExtensionProperties(physical, NULL, &n, NULL);
  VkExtensionProperties *all = calloc(n + 1, sizeof *all);
  vkEnumerateDeviceExtensionProperties(physical, NULL, &n, all);
  int found = 0;
  for (uint32_t i = 0; i < n; ++i) {
    found |= !strcmp(all[i].extensionName, name);
  }
  free(all);
  return found;
}

static int open_device(vk_t *v) {
  const char *extensions[] = {
    VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME,
    VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME,
    VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME,
    VK_EXT_QUEUE_FAMILY_FOREIGN_EXTENSION_NAME,
  };
  for (int i = 0; i < 4; ++i) {
    if (!has_extension(v->physical, extensions[i])) {
      return fail("Vulkan has no %s", extensions[i]);
    }
  }
  uint32_t n = 0;
  vkGetPhysicalDeviceQueueFamilyProperties(v->physical, &n, NULL);
  VkQueueFamilyProperties *families = calloc(n + 1, sizeof *families);
  vkGetPhysicalDeviceQueueFamilyProperties(v->physical, &n, families);
  v->family = UINT32_MAX;
  for (uint32_t i = 0; i < n && v->family == UINT32_MAX; ++i) {
    if (families[i].queueFlags & VK_QUEUE_COMPUTE_BIT) {
      v->family = i;
    }
  }
  free(families);
  if (v->family == UINT32_MAX) {
    return fail("no compute queue");
  }
  float priority = 1;
  VkDeviceQueueCreateInfo queue = {VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, NULL, 0, v->family, 1, &priority};
  VkDeviceCreateInfo info = {.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .queueCreateInfoCount = 1, .pQueueCreateInfos = &queue, .enabledExtensionCount = 4, .ppEnabledExtensionNames = extensions};
  VkResult r = vkCreateDevice(v->physical, &info, NULL, &v->device);
  if (r) {
    return fail("vkCreateDevice: %d", r);
  }
  vkGetDeviceQueue(v->device, v->family, 0, &v->queue);
  vkGetPhysicalDeviceMemoryProperties(v->physical, &v->memory);
  VkCommandPoolCreateInfo pool = {VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, NULL, 0, v->family};
  if (vkCreateCommandPool(v->device, &pool, NULL, &v->pool)) {
    return fail("vkCreateCommandPool");
  }
  v->get_fd = (PFN_vkGetMemoryFdKHR) vkGetDeviceProcAddr(v->device, "vkGetMemoryFdKHR");
  v->fd_properties = (PFN_vkGetMemoryFdPropertiesKHR) vkGetDeviceProcAddr(v->device, "vkGetMemoryFdPropertiesKHR");
  v->image_modifier = (PFN_vkGetImageDrmFormatModifierPropertiesEXT) vkGetDeviceProcAddr(v->device, "vkGetImageDrmFormatModifierPropertiesEXT");
  return 1;
}

static VkCommandBuffer begin(vk_t *v) {
  VkCommandBuffer c = NULL;
  VkCommandBufferAllocateInfo allocate = {VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, NULL, v->pool, VK_COMMAND_BUFFER_LEVEL_PRIMARY, 1};
  vkAllocateCommandBuffers(v->device, &allocate, &c);
  VkCommandBufferBeginInfo info = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO, .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
  vkBeginCommandBuffer(c, &info);
  return c;
}

static int finish(vk_t *v, VkCommandBuffer c) {
  vkEndCommandBuffer(c);
  VkSubmitInfo submit = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &c};
  VkResult r = vkQueueSubmit(v->queue, 1, &submit, VK_NULL_HANDLE);
  if (!r) {
    r = vkQueueWaitIdle(v->queue);
  }
  vkFreeCommandBuffers(v->device, v->pool, 1, &c);
  return r ? fail("Vulkan submit: %d", r) : 1;
}

static void barrier(VkCommandBuffer c, VkImage image, VkImageLayout from, VkImageLayout to, uint32_t from_family, uint32_t to_family) {
  VkImageMemoryBarrier b = {VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER, NULL, VK_ACCESS_MEMORY_WRITE_BIT, VK_ACCESS_MEMORY_READ_BIT | VK_ACCESS_MEMORY_WRITE_BIT, from, to, from_family, to_family, image, {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1}};
  vkCmdPipelineBarrier(c, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, 0, 0, NULL, 0, NULL, 1, &b);
}

typedef struct {
  VkBuffer buffer;
  VkDeviceMemory memory;
  void *map;
} buffer_t;

static void free_buffer(vk_t *v, buffer_t *b) {
  vkDestroyBuffer(v->device, b->buffer, NULL);
  vkFreeMemory(v->device, b->memory, NULL);
}

// A mapped staging buffer, or an exportable one in GPU memory.
static int make_buffer(vk_t *v, VkDeviceSize size, int exported, buffer_t *out) {
  memset(out, 0, sizeof *out);
  VkExternalMemoryBufferCreateInfo external = {VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO, NULL, DMABUF};
  VkBufferCreateInfo info = {.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .pNext = exported ? &external : NULL, .size = size, .usage = VK_BUFFER_USAGE_TRANSFER_SRC_BIT | VK_BUFFER_USAGE_TRANSFER_DST_BIT};
  VkResult r = vkCreateBuffer(v->device, &info, NULL, &out->buffer);
  if (r) {
    return fail("vkCreateBuffer: %d", r);
  }
  VkMemoryRequirements need;
  vkGetBufferMemoryRequirements(v->device, out->buffer, &need);
  int type = memory_type(v, need.memoryTypeBits, exported ? VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT : VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
  VkMemoryDedicatedAllocateInfo dedicated = {VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO, NULL, VK_NULL_HANDLE, out->buffer};
  VkExportMemoryAllocateInfo export = {VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO, &dedicated, DMABUF};
  VkMemoryAllocateInfo allocate = {VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, exported ? &export : NULL, need.size, (uint32_t) type};
  if (type < 0 || (r = vkAllocateMemory(v->device, &allocate, NULL, &out->memory))) {
    free_buffer(v, out);
    return fail("buffer memory: type %d, error %d", type, r);
  }
  r = vkBindBufferMemory(v->device, out->buffer, out->memory, 0);
  if (!r && !exported) {
    r = vkMapMemory(v->device, out->memory, 0, VK_WHOLE_SIZE, 0, &out->map);
  }
  if (r) {
    free_buffer(v, out);
    return fail("buffer bind or map: %d", r);
  }
  return 1;
}

static int export_fd(vk_t *v, VkDeviceMemory memory) {
  VkMemoryGetFdInfoKHR info = {VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR, NULL, memory, DMABUF};
  int fd = -1;
  VkResult r = v->get_fd(v->device, &info, &fd);
  if (r) {
    fail("vkGetMemoryFdKHR: %d", r);
    return -1;
  }
  return fd;
}

// The format's one-plane modifiers with all of `features`.
static int vk_modifiers(const vk_t *v, const format_t *f, VkFormatFeatureFlags features, uint64_t *mods) {
  VkDrmFormatModifierPropertiesEXT all[MAX_MODS];
  VkDrmFormatModifierPropertiesListEXT list = {VK_STRUCTURE_TYPE_DRM_FORMAT_MODIFIER_PROPERTIES_LIST_EXT, NULL, MAX_MODS, all};
  VkFormatProperties2 properties = {VK_STRUCTURE_TYPE_FORMAT_PROPERTIES_2, &list, {0}};
  vkGetPhysicalDeviceFormatProperties2(v->physical, f->vk, &properties);
  int n = 0;
  for (uint32_t i = 0; i < list.drmFormatModifierCount; ++i) {
    if (all[i].drmFormatModifierPlaneCount == 1 && (all[i].drmFormatModifierTilingFeatures & features) == features) {
      mods[n++] = all[i].drmFormatModifier;
    }
  }
  return n;
}

static int image_supported(const vk_t *v, const format_t *f, uint64_t mod, VkImageUsageFlags usage, VkExternalMemoryFeatureFlags want) {
  VkPhysicalDeviceImageDrmFormatModifierInfoEXT modifier = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_DRM_FORMAT_MODIFIER_INFO_EXT, .drmFormatModifier = mod};
  VkPhysicalDeviceExternalImageFormatInfo external = {VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_IMAGE_FORMAT_INFO, &modifier, DMABUF};
  VkPhysicalDeviceImageFormatInfo2 info = {VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_FORMAT_INFO_2, &external, f->vk, VK_IMAGE_TYPE_2D, VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT, usage, 0};
  VkExternalImageFormatProperties out = {.sType = VK_STRUCTURE_TYPE_EXTERNAL_IMAGE_FORMAT_PROPERTIES};
  VkImageFormatProperties2 properties = {.sType = VK_STRUCTURE_TYPE_IMAGE_FORMAT_PROPERTIES_2, .pNext = &out};
  VkResult r = vkGetPhysicalDeviceImageFormatProperties2(v->physical, &info, &properties);
  if (r) {
    return fail("Vulkan refuses the image (%d)", r);
  }
  if ((out.externalMemoryProperties.externalMemoryFeatures & want) != want) {
    return fail("Vulkan can't share the image (features %#x)", out.externalMemoryProperties.externalMemoryFeatures);
  }
  return 1;
}

// ---------------------------------------------------------------- EGL and GL

typedef struct {
  EGLDisplay display;
  EGLContext context;
  int norm16;
  GLuint program, fbo, target;
} gl_t;

static PFNEGLCREATEIMAGEKHRPROC create_image;
static PFNEGLDESTROYIMAGEKHRPROC destroy_image;
static PFNEGLQUERYDMABUFMODIFIERSEXTPROC query_modifiers;
static PFNGLEGLIMAGETARGETTEXTURE2DOESPROC image_texture;
static PFNGLEGLIMAGETARGETTEXSTORAGEEXTPROC image_storage;

static GLuint shader(GLenum kind, const char *source) {
  GLuint s = glCreateShader(kind);
  glShaderSource(s, 1, &source, NULL);
  glCompileShader(s);
  return s;
}

static int open_gl(gl_t *g, EGLDeviceEXT device) {
  PFNEGLGETPLATFORMDISPLAYEXTPROC get_display = (PFNEGLGETPLATFORMDISPLAYEXTPROC) eglGetProcAddress("eglGetPlatformDisplayEXT");
  g->display = get_display(EGL_PLATFORM_DEVICE_EXT, device, NULL);
  if (!g->display || !eglInitialize(g->display, NULL, NULL)) {
    return fail("eglInitialize: %#x", eglGetError());
  }
  const char *extensions = eglQueryString(g->display, EGL_EXTENSIONS);
  if (!strstr(extensions, "EGL_EXT_image_dma_buf_import_modifiers")) {
    return fail("EGL has no EGL_EXT_image_dma_buf_import_modifiers");
  }
  eglBindAPI(EGL_OPENGL_ES_API);
  EGLint want[] = {EGL_SURFACE_TYPE, 0, EGL_RENDERABLE_TYPE, EGL_OPENGL_ES3_BIT, EGL_NONE};
  EGLConfig config;
  EGLint n = 0;
  eglChooseConfig(g->display, want, &config, 1, &n);
  EGLint version[] = {EGL_CONTEXT_MAJOR_VERSION, 3, EGL_NONE};
  g->context = n ? eglCreateContext(g->display, config, EGL_NO_CONTEXT, version) : EGL_NO_CONTEXT;
  if (!g->context || !eglMakeCurrent(g->display, EGL_NO_SURFACE, EGL_NO_SURFACE, g->context)) {
    return fail("no OpenGL ES 3 context: %#x", eglGetError());
  }
  create_image = (PFNEGLCREATEIMAGEKHRPROC) eglGetProcAddress("eglCreateImageKHR");
  destroy_image = (PFNEGLDESTROYIMAGEKHRPROC) eglGetProcAddress("eglDestroyImageKHR");
  query_modifiers = (PFNEGLQUERYDMABUFMODIFIERSEXTPROC) eglGetProcAddress("eglQueryDmaBufModifiersEXT");
  image_texture = (PFNGLEGLIMAGETARGETTEXTURE2DOESPROC) eglGetProcAddress("glEGLImageTargetTexture2DOES");
  image_storage = strstr((const char *) glGetString(GL_EXTENSIONS), "GL_EXT_EGL_image_storage") ? (PFNGLEGLIMAGETARGETTEXSTORAGEEXTPROC) eglGetProcAddress("glEGLImageTargetTexStorageEXT") : NULL;
  g->norm16 = strstr((const char *) glGetString(GL_EXTENSIONS), "GL_EXT_texture_norm16") != NULL;
  // Samples the picture as Hestia does and writes the exact 16-bit values.
  g->program = glCreateProgram();
  glAttachShader(g->program, shader(GL_VERTEX_SHADER, "#version 300 es\nvoid main() { vec2 p = vec2(gl_VertexID & 1, gl_VertexID >> 1); gl_Position = vec4(p * 4.0 - 1.0, 0.0, 1.0); }"));
  glAttachShader(g->program, shader(GL_FRAGMENT_SHADER, "#version 300 es\nprecision highp float; precision highp int; precision highp sampler2D;\nuniform sampler2D t; out uvec4 o;\nvoid main() { o = uvec4(texelFetch(t, ivec2(gl_FragCoord.xy), 0) * 65535.0 + 0.5); }"));
  glLinkProgram(g->program);
  GLint linked = 0;
  glGetProgramiv(g->program, GL_LINK_STATUS, &linked);
  glGenFramebuffers(1, &g->fbo);
  return linked ? 1 : fail("the GL program didn't link");
}

static void close_gl(gl_t *g) {
  if (g->display) {
    eglMakeCurrent(g->display, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    eglTerminate(g->display);
  }
}

// 0: EGL doesn't list it, 1: it does, -1: only as an external texture.
static int egl_supports(const gl_t *g, const format_t *f, uint64_t mod) {
  EGLuint64KHR mods[MAX_MODS];
  EGLBoolean external[MAX_MODS];
  EGLint n = 0;
  if (!query_modifiers(g->display, (EGLint) f->drm, MAX_MODS, mods, external, &n)) {
    return 0;
  }
  for (EGLint i = 0; i < n; ++i) {
    if (mods[i] == mod) {
      return external[i] ? -1 : 1;
    }
  }
  return 0;
}

static EGLImageKHR import_image(const gl_t *g, const format_t *f, int w, int h, int fd, uint64_t offset, uint64_t pitch, uint64_t mod) {
  EGLint a[] = {
    EGL_WIDTH, w, EGL_HEIGHT, h, EGL_LINUX_DRM_FOURCC_EXT, (EGLint) f->drm,
    EGL_DMA_BUF_PLANE0_FD_EXT, fd, EGL_DMA_BUF_PLANE0_OFFSET_EXT, (EGLint) offset, EGL_DMA_BUF_PLANE0_PITCH_EXT, (EGLint) pitch,
    EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT, (EGLint) (mod & 0xffffffff), EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT, (EGLint) (mod >> 32),
    EGL_NONE,
  };
  if (mod == MOD_INVALID) {
    a[12] = EGL_NONE;
  }
  return create_image(g->display, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, a);
}

static void clear_gl_errors(void) {
  for (int i = 0; i < 16 && glGetError(); ++i) {
  }
}

static GLuint texture_of(EGLImageKHR image) {
  GLuint texture;
  clear_gl_errors();
  glGenTextures(1, &texture);
  glActiveTexture(GL_TEXTURE0);
  glBindTexture(GL_TEXTURE_2D, texture);
  image_texture(GL_TEXTURE_2D, image);
  glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
  glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
  return texture;
}

// ---------------------------------------------------------------- Tests

// A 10-bit code in the top bits, as PyroWave writes it.
static uint32_t code(const format_t *f, int x, int y) {
  return f->bytes == 1 ? (uint32_t) (x * 7 + y * 13) & 255 : ((uint32_t) (x * 7 + y * 13) & 1023) << 6;
}

// Draws the shared picture with GL and compares every pixel.
static int gl_reads(gl_t *g, const format_t *f, int w, int h, int fd, uint64_t offset, uint64_t pitch, uint64_t mod) {
  EGLImageKHR image = import_image(g, f, w, h, fd, offset, pitch, mod);
  if (!image) {
    return fail("EGL import: %#x", eglGetError());
  }
  GLuint texture = texture_of(image), target;
  GLenum error = glGetError();
  int ok = !error || fail("GL texture from the image: %#x", error);
  glGenTextures(1, &target);
  if (ok) {
    glBindTexture(GL_TEXTURE_2D, target);
    glTexStorage2D(GL_TEXTURE_2D, 1, GL_RGBA32UI, w, h);
    glBindFramebuffer(GL_FRAMEBUFFER, g->fbo);
    glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, target, 0);
    glBindTexture(GL_TEXTURE_2D, texture);
    glViewport(0, 0, w, h);
    glUseProgram(g->program);
    glDrawArrays(GL_TRIANGLES, 0, 3);
    uint32_t *out = malloc((size_t) w * h * 16);
    glReadPixels(0, 0, w, h, GL_RGBA_INTEGER, GL_UNSIGNED_INT, out);
    error = glGetError();
    ok = !error || fail("GL draw: %#x", error);
    long wrong = 0;
    for (int i = 0; ok && i < w * h; ++i) {
      uint32_t want = code(f, i % w, i / w) * (f->bytes == 1 ? 257 : 1);
      uint32_t got = out[i * 4];
      wrong += got > want + 1 || got + 1 < want;
    }
    if (wrong) {
      ok = fail("%ld of %d pixels are wrong", wrong, w * h);
    }
    free(out);
  }
  glDeleteTextures(1, &target);
  glDeleteTextures(1, &texture);
  destroy_image(g->display, image);
  return ok;
}

static void fill(const format_t *f, void *map, int w, int h, uint64_t pitch) {
  for (int y = 0; y < h; ++y) {
    for (int x = 0; x < w; ++x) {
      uint8_t *p = (uint8_t *) map + y * pitch + (uint64_t) x * f->bytes;
      if (f->bytes == 1) {
        *p = (uint8_t) code(f, x, y);
      } else {
        *(uint16_t *) p = (uint16_t) code(f, x, y);
      }
    }
  }
}

static int check_gl(const gl_t *g, const format_t *f) {
  return f->bytes == 1 || g->norm16 || fail("OpenGL has no 16-bit textures");
}

// Vulkan buffer -> DMA-BUF -> GL: what Vulkan Video in Hestia does.
static int buffer_to_gl(vk_t *v, gl_t *g, const format_t *f, int w, int h) {
  uint64_t pitch = ((uint64_t) w * f->bytes + 255) & ~255ull;
  buffer_t staging, shared;
  if (!make_buffer(v, pitch * h, 0, &staging)) {
    return 0;
  }
  fill(f, staging.map, w, h, pitch);
  int ok = make_buffer(v, pitch * h, 1, &shared);
  if (ok) {
    VkCommandBuffer c = begin(v);
    VkBufferCopy copy = {0, 0, pitch * h};
    vkCmdCopyBuffer(c, staging.buffer, shared.buffer, 1, &copy);
    VkBufferMemoryBarrier b = {VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER, NULL, VK_ACCESS_MEMORY_WRITE_BIT, 0, v->family, VK_QUEUE_FAMILY_FOREIGN_EXT, shared.buffer, 0, VK_WHOLE_SIZE};
    vkCmdPipelineBarrier(c, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, 0, 0, NULL, 1, &b, 0, NULL);
    ok = finish(v, c);
    int fd = ok ? export_fd(v, shared.memory) : -1;
    ok = fd >= 0 && gl_reads(g, f, w, h, fd, 0, pitch, MOD_LINEAR);
    if (fd >= 0) {
      close(fd);
    }
    free_buffer(v, &shared);
  }
  free_buffer(v, &staging);
  return ok;
}

// Vulkan image that compute shaders can write -> DMA-BUF -> GL: what the
// PyroWave decoder would do.
static int image_to_gl(vk_t *v, gl_t *g, const format_t *f, int w, int h, uint64_t mod) {
  VkImageUsageFlags usage = VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT;
  uint64_t mods[MAX_MODS];
  int n = vk_modifiers(v, f, VK_FORMAT_FEATURE_STORAGE_IMAGE_BIT, mods), listed = 0;
  for (int i = 0; i < n; ++i) {
    listed |= mods[i] == mod;
  }
  if (!listed) {
    return fail("Vulkan shaders can't write this format and layout");
  }
  if (!image_supported(v, f, mod, usage, VK_EXTERNAL_MEMORY_FEATURE_EXPORTABLE_BIT)) {
    return 0;
  }
  VkImageDrmFormatModifierListCreateInfoEXT list = {VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT, NULL, 1, &mod};
  VkExternalMemoryImageCreateInfo external = {VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO, &list, DMABUF};
  VkImageCreateInfo info = {.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO, .pNext = &external, .imageType = VK_IMAGE_TYPE_2D, .format = f->vk, .extent = {(uint32_t) w, (uint32_t) h, 1}, .mipLevels = 1, .arrayLayers = 1, .samples = VK_SAMPLE_COUNT_1_BIT, .tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT, .usage = usage};
  VkImage image = VK_NULL_HANDLE;
  VkDeviceMemory memory = VK_NULL_HANDLE;
  VkResult r = vkCreateImage(v->device, &info, NULL, &image);
  if (r) {
    return fail("vkCreateImage: %d", r);
  }
  VkMemoryRequirements need;
  vkGetImageMemoryRequirements(v->device, image, &need);
  VkMemoryDedicatedAllocateInfo dedicated = {VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO, NULL, image, VK_NULL_HANDLE};
  VkExportMemoryAllocateInfo export = {VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO, &dedicated, DMABUF};
  int type = memory_type(v, need.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
  VkMemoryAllocateInfo allocate = {VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, &export, need.size, (uint32_t) (type < 0 ? 0 : type)};
  r = vkAllocateMemory(v->device, &allocate, NULL, &memory);
  if (!r) {
    r = vkBindImageMemory(v->device, image, memory, 0);
  }
  int ok = !r || fail("image memory: %d", r);
  buffer_t staging;
  if (ok && (ok = make_buffer(v, (uint64_t) w * f->bytes * h, 0, &staging))) {
    fill(f, staging.map, w, h, (uint64_t) w * f->bytes);
    VkCommandBuffer c = begin(v);
    barrier(c, image, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_GENERAL, VK_QUEUE_FAMILY_IGNORED, VK_QUEUE_FAMILY_IGNORED);
    VkBufferImageCopy copy = {.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1}, .imageExtent = info.extent};
    vkCmdCopyBufferToImage(c, staging.buffer, image, VK_IMAGE_LAYOUT_GENERAL, 1, &copy);
    barrier(c, image, VK_IMAGE_LAYOUT_GENERAL, VK_IMAGE_LAYOUT_GENERAL, v->family, VK_QUEUE_FAMILY_FOREIGN_EXT);
    ok = finish(v, c);
    VkImageSubresource plane = {VK_IMAGE_ASPECT_MEMORY_PLANE_0_BIT_EXT, 0, 0};
    VkSubresourceLayout layout;
    vkGetImageSubresourceLayout(v->device, image, &plane, &layout);
    int fd = ok ? export_fd(v, memory) : -1;
    ok = fd >= 0 && gl_reads(g, f, w, h, fd, layout.offset, layout.rowPitch, mod);
    if (fd >= 0) {
      close(fd);
    }
    free_buffer(v, &staging);
  }
  vkDestroyImage(v->device, image, NULL);
  vkFreeMemory(v->device, memory, NULL);
  return ok;
}

// GBM picture, drawn by GL, read by Vulkan: what a Hermes host does.
static int gbm_to_vulkan(vk_t *v, gl_t *g, struct gbm_device *gbm, const format_t *f, int linear) {
  const int w = 640, h = 360;
  if (!gbm) {
    return fail("GBM doesn't open on this GPU");
  }
  if (f->bytes / f->channels > 1 && !g->norm16) {
    return fail("OpenGL has no 16-bit textures");
  }
  struct gbm_bo *bo = gbm_bo_create(gbm, w, h, f->drm, GBM_BO_USE_RENDERING | (linear ? GBM_BO_USE_LINEAR : 0));
  if (!bo) {
    return fail("GBM can't make it");
  }
  uint64_t mod = gbm_bo_get_modifier(bo), pitch = gbm_bo_get_stride_for_plane(bo, 0), offset = gbm_bo_get_offset(bo, 0);
  if (linear && mod == MOD_INVALID) {
    mod = MOD_LINEAR;  // radeonsi doesn't name it; Hermes assumes the same
  }
  int planes = gbm_bo_get_plane_count(bo), fd = gbm_bo_get_fd(bo);
  int ok = planes == 1 || fail("GBM gave %d planes (layout %#llx)", planes, (unsigned long long) mod);
  EGLImageKHR egl = ok ? import_image(g, f, w, h, fd, offset, pitch, mod) : NULL;
  if (ok && !egl) {
    ok = fail("EGL import: %#x", eglGetError());
  }
  if (ok) {
    GLuint texture = texture_of(egl);
    GLenum bind = glGetError();
    if (bind && image_storage) {
      // Hermes' second way, for drivers that refuse the first.
      glDeleteTextures(1, &texture);
      glGenTextures(1, &texture);
      glBindTexture(GL_TEXTURE_2D, texture);
      image_storage(GL_TEXTURE_2D, egl, NULL);
      bind = glGetError();
    }
    glBindFramebuffer(GL_FRAMEBUFFER, g->fbo);
    glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, texture, 0);
    GLenum status = glCheckFramebufferStatus(GL_FRAMEBUFFER);
    ok = bind ? fail("GL texture from the image: %#x", bind) : status == GL_FRAMEBUFFER_COMPLETE || fail("OpenGL can't draw to it (%#x)", status);
    if (ok) {
      glClearColor(0.25f, 0.75f, 0, 1);
      glClear(GL_COLOR_BUFFER_BIT);
    }
    glFinish();
    GLenum error = glGetError();
    ok = ok && (!error || fail("GL draw: %#x", error));
    glDeleteTextures(1, &texture);
  }
  if (egl) {
    destroy_image(g->display, egl);
  }
  VkImageUsageFlags usage = VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT;
  if (ok && mod == MOD_INVALID) {
    ok = fail("not usable: the driver doesn't name its layout (Hermes then uses linear)");
  }
  ok = ok && image_supported(v, f, mod, usage, VK_EXTERNAL_MEMORY_FEATURE_IMPORTABLE_BIT);
  VkImage image = VK_NULL_HANDLE;
  VkDeviceMemory memory = VK_NULL_HANDLE;
  if (ok) {
    VkSubresourceLayout layout = {.offset = offset, .rowPitch = pitch};
    VkImageDrmFormatModifierExplicitCreateInfoEXT explicit = {VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT, NULL, mod, 1, &layout};
    VkExternalMemoryImageCreateInfo external = {VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO, &explicit, DMABUF};
    VkImageCreateInfo info = {.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO, .pNext = &external, .imageType = VK_IMAGE_TYPE_2D, .format = f->vk, .extent = {(uint32_t) w, (uint32_t) h, 1}, .mipLevels = 1, .arrayLayers = 1, .samples = VK_SAMPLE_COUNT_1_BIT, .tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT, .usage = usage};
    VkResult r = vkCreateImage(v->device, &info, NULL, &image);
    ok = !r || fail("Vulkan image for the import: %d", r);
    if (ok) {
      VkMemoryRequirements need;
      vkGetImageMemoryRequirements(v->device, image, &need);
      VkMemoryFdPropertiesKHR fd_info = {VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR, NULL, 0};
      v->fd_properties(v->device, DMABUF, fd, &fd_info);
      int type = memory_type(v, need.memoryTypeBits & fd_info.memoryTypeBits, 0);
      int own = dup(fd);
      VkMemoryDedicatedAllocateInfo dedicated = {VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO, NULL, image, VK_NULL_HANDLE};
      VkImportMemoryFdInfoKHR import = {VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR, &dedicated, DMABUF, own};
      VkMemoryAllocateInfo allocate = {VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, &import, need.size, (uint32_t) (type < 0 ? 0 : type)};
      r = type < 0 ? VK_ERROR_INVALID_EXTERNAL_HANDLE : vkAllocateMemory(v->device, &allocate, NULL, &memory);
      if (r) {
        close(own);
      } else {
        r = vkBindImageMemory(v->device, image, memory, 0);
      }
      ok = !r || fail("Vulkan import: %d", r);
    }
  }
  buffer_t out;
  if (ok && (ok = make_buffer(v, (uint64_t) w * h * f->bytes, 0, &out))) {
    VkCommandBuffer c = begin(v);
    barrier(c, image, VK_IMAGE_LAYOUT_GENERAL, VK_IMAGE_LAYOUT_GENERAL, VK_QUEUE_FAMILY_FOREIGN_EXT, v->family);
    VkBufferImageCopy copy = {.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1}, .imageExtent = {(uint32_t) w, (uint32_t) h, 1}};
    vkCmdCopyImageToBuffer(c, image, VK_IMAGE_LAYOUT_GENERAL, out.buffer, 1, &copy);
    ok = finish(v, c);
    long wrong = 0;
    for (int i = 0; ok && i < w * h * f->channels; ++i) {
      double got = f->bytes / f->channels == 1 ? ((uint8_t *) out.map)[i] / 255.0 : ((uint16_t *) out.map)[i] / 65535.0;
      double want = i % f->channels ? 0.75 : 0.25;
      wrong += got > want + 0.005 || got < want - 0.005;
    }
    if (wrong) {
      ok = fail("%ld of %d values are wrong", wrong, w * h * f->channels);
    }
    free_buffer(v, &out);
  }
  vkDestroyImage(v->device, image, NULL);
  vkFreeMemory(v->device, memory, NULL);
  close(fd);
  gbm_bo_destroy(bo);
  return ok;
}

static void report(const char *test, const char *format, int ok) {
  printf("  %-34s %-7s %s%s\n", test, format, ok ? "ok" : "FAILED: ", ok ? "" : why);
  fflush(stdout);
}

static const char *render_node(EGLDeviceEXT device) {
  PFNEGLQUERYDEVICESTRINGEXTPROC query = (PFNEGLQUERYDEVICESTRINGEXTPROC) eglGetProcAddress("eglQueryDeviceStringEXT");
  const char *extensions = query(device, EGL_EXTENSIONS);
  if (!extensions || !strstr(extensions, "EGL_EXT_device_drm_render_node")) {
    return NULL;
  }
  return query(device, 0x3377 /* EGL_DRM_RENDER_NODE_FILE_EXT */);
}

static void test_gpu(vk_t *v, EGLDeviceEXT device, const char *node) {
  gl_t g = {0};
  if (!open_device(v) || !open_gl(&g, device)) {
    printf("  not tested: %s\n", why);
    close_gl(&g);
    return;
  }
  printf("  OpenGL: %s, 16-bit textures: %s\n", glGetString(GL_VERSION), g.norm16 ? "yes" : "no");
  static const int sizes[2][2] = {{1920, 1080}, {683, 384}};
  const format_t *client[] = {&R8, &R16};
  printf(" Client (picture from Vulkan to OpenGL)\n");
  for (int i = 0; i < 2; ++i) {
    const format_t *f = client[i];
    // Only told, not obeyed: Hestia imports without asking.
    int listed = egl_supports(&g, f, MOD_LINEAR);
    printf("  EGL lists linear %s: %s\n", f->name, listed == 1 ? "yes" : listed ? "only as an external texture" : "no");
    for (int s = 0; s < 2; ++s) {
      char name[64];
      int w = sizes[s][0], h = sizes[s][1];
      snprintf(name, sizeof name, "linear buffer %dx%d", w, h);
      report(name, f->name, check_gl(&g, f) && buffer_to_gl(v, &g, f, w, h));
      snprintf(name, sizeof name, "linear image %dx%d", w, h);
      report(name, f->name, check_gl(&g, f) && image_to_gl(v, &g, f, w, h, MOD_LINEAR));
    }
    // The first tiled layout both sides take.
    uint64_t mods[MAX_MODS], tiled = MOD_INVALID;
    int n = vk_modifiers(v, f, VK_FORMAT_FEATURE_STORAGE_IMAGE_BIT, mods);
    for (int want = 1; want >= -1 && tiled == MOD_INVALID; want -= 2) {
      for (int m = 0; m < n && tiled == MOD_INVALID; ++m) {
        if (mods[m] != MOD_LINEAR && egl_supports(&g, f, mods[m]) == want) {
          tiled = mods[m];
        }
      }
    }
    if (tiled == MOD_INVALID) {
      fail("no tiled layout that both Vulkan and EGL take");
      report("tiled image 1920x1080", f->name, 0);
    } else {
      char name[64];
      snprintf(name, sizeof name, "tiled image %#llx", (unsigned long long) tiled);
      report(name, f->name, check_gl(&g, f) && image_to_gl(v, &g, f, 1920, 1080, tiled));
    }
  }
  int fd = node ? open(node, O_RDWR | O_CLOEXEC) : -1;
  struct gbm_device *gbm = fd >= 0 ? gbm_create_device(fd) : NULL;
  const format_t *host[] = {&R8, &GR88, &R16, &GR1616};
  printf(" Host (picture from OpenGL to Vulkan, made by GBM; one ok per format is enough)\n");
  for (int i = 0; i < 4; ++i) {
    report("GBM, driver's own layout", host[i]->name, gbm_to_vulkan(v, &g, gbm, host[i], 0));
    report("GBM, linear", host[i]->name, gbm_to_vulkan(v, &g, gbm, host[i], 1));
  }
  if (gbm) {
    gbm_device_destroy(gbm);
  }
  if (fd >= 0) {
    close(fd);
  }
  close_gl(&g);
}

int main(void) {
  printf("r16-probe 1\n");
  VkApplicationInfo app = {.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .apiVersion = VK_API_VERSION_1_2};
  VkInstanceCreateInfo info = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app};
  VkResult r = vkCreateInstance(&info, NULL, &instance);
  if (r) {
    printf("Vulkan doesn't start: %d\n", r);
    return 1;
  }
  const char *client = eglQueryString(EGL_NO_DISPLAY, EGL_EXTENSIONS);
  PFNEGLQUERYDEVICESEXTPROC query_devices = (PFNEGLQUERYDEVICESEXTPROC) eglGetProcAddress("eglQueryDevicesEXT");
  if (!client || !strstr(client, "EGL_EXT_platform_device") || !query_devices) {
    printf("EGL can't list the GPUs\n");
    return 1;
  }
  EGLDeviceEXT devices[16];
  EGLint device_count = 0;
  query_devices(16, devices, &device_count);
  VkPhysicalDevice physical[16];
  uint32_t n = 16;
  vkEnumeratePhysicalDevices(instance, &n, physical);
  for (uint32_t i = 0; i < n; ++i) {
    vk_t v = {.physical = physical[i]};
    VkPhysicalDeviceDrmPropertiesEXT drm = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT};
    VkPhysicalDeviceDriverProperties driver = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRIVER_PROPERTIES, .pNext = has_extension(v.physical, VK_EXT_PHYSICAL_DEVICE_DRM_EXTENSION_NAME) ? &drm : NULL};
    VkPhysicalDeviceProperties2 properties = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, .pNext = &driver};
    vkGetPhysicalDeviceProperties2(v.physical, &properties);
    printf("\n%s (%s %s)\n", properties.properties.deviceName, driver.driverName, driver.driverInfo);
    int software = properties.properties.deviceType == VK_PHYSICAL_DEVICE_TYPE_CPU, tested = 0;
    for (EGLint d = 0; d < device_count && !tested; ++d) {
      const char *node = render_node(devices[d]);
      struct stat st;
      int same = node ? drm.hasRender && !stat(node, &st) && major(st.st_rdev) == drm.renderMajor && minor(st.st_rdev) == drm.renderMinor : software;
      if (same) {
        test_gpu(&v, devices[d], node);
        tested = 1;
      }
    }
    if (!tested) {
      printf("  not tested: EGL has no matching GPU\n");
    }
    if (v.device) {
      vkDeviceWaitIdle(v.device);
      vkDestroyCommandPool(v.device, v.pool, NULL);
      vkDestroyDevice(v.device, NULL);
    }
  }
  vkDestroyInstance(instance, NULL);
  return 0;
}
