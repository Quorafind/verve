//! Shared test harness for compiling real C `.node` native addons with the host C compiler
//! (`clang`, `cc`, or MSVC `cl`) and loading them into `verve-napi` / `verve`.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Returns a C header declaring Node-API v10 types and resolving every `napi_*` / `node_api_*`
/// symbol from the host executable's export table (`GetModuleHandleW(NULL)` on Windows; dynamic
/// symbol lookup from the host binary on Unix).
const NAPI_TEST_HEADER: &str = r#"
#ifndef VERVE_TEST_NODE_API_H
#define VERVE_TEST_NODE_API_H

#include <stddef.h>
#include <stdint.h>
#include <stdbool.h>
#include <string.h>

typedef struct napi_env__* napi_env;
typedef struct napi_value__* napi_value;
typedef struct napi_ref__* napi_ref;
typedef struct napi_handle_scope__* napi_handle_scope;
typedef struct napi_escapable_handle_scope__* napi_escapable_handle_scope;
typedef struct napi_callback_info__* napi_callback_info;
typedef struct napi_deferred__* napi_deferred;
typedef struct napi_async_work__* napi_async_work;
typedef struct napi_async_context__* napi_async_context;
typedef struct napi_callback_scope__* napi_callback_scope;
typedef struct napi_threadsafe_function__* napi_threadsafe_function;
typedef struct napi_async_cleanup_hook_handle__* napi_async_cleanup_hook_handle;

typedef enum {
  napi_ok = 0,
  napi_invalid_arg,
  napi_object_expected,
  napi_string_expected,
  napi_name_expected,
  napi_function_expected,
  napi_number_expected,
  napi_boolean_expected,
  napi_array_expected,
  napi_generic_failure,
  napi_pending_exception,
  napi_cancelled,
  napi_escape_called_twice,
  napi_handle_scope_mismatch,
  napi_callback_scope_mismatch,
  napi_queue_full,
  napi_closing,
  napi_bigint_expected,
  napi_date_expected,
  napi_arraybuffer_expected,
  napi_detachable_arraybuffer_expected,
  napi_would_deadlock,
  napi_no_external_buffers_allowed,
  napi_cannot_run_js,
} napi_status;

typedef enum {
  napi_undefined = 0,
  napi_null,
  napi_boolean,
  napi_number,
  napi_string,
  napi_symbol,
  napi_object,
  napi_function,
  napi_external,
  napi_bigint,
} napi_valuetype;

typedef enum {
  napi_default = 0,
  napi_writable = 1 << 0,
  napi_enumerable = 1 << 1,
  napi_configurable = 1 << 2,
  napi_static = 1 << 10,
  napi_default_method = napi_writable | napi_configurable,
  napi_default_jsproperty = napi_writable | napi_enumerable | napi_configurable,
} napi_property_attributes;

typedef enum {
  napi_key_include_prototypes = 0,
  napi_key_own_only = 1,
} napi_key_collection_mode;

typedef enum {
  napi_key_all_properties = 0,
  napi_key_writable = 1,
  napi_key_enumerable = 1 << 1,
  napi_key_configurable = 1 << 2,
  napi_key_skip_strings = 1 << 3,
  napi_key_skip_symbols = 1 << 4,
} napi_key_filter;

typedef enum {
  napi_key_keep_numbers = 0,
  napi_key_numbers_to_strings = 1,
} napi_key_conversion;

typedef struct {
  uint64_t lower;
  uint64_t upper;
} napi_type_tag;

typedef enum {
  napi_int8_array = 0,
  napi_uint8_array,
  napi_uint8_clamped_array,
  napi_int16_array,
  napi_uint16_array,
  napi_int32_array,
  napi_uint32_array,
  napi_float32_array,
  napi_float64_array,
  napi_bigint64_array,
  napi_biguint64_array,
  napi_float16_array,
} napi_typedarray_type;

typedef enum {
  napi_tsfn_release = 0,
  napi_tsfn_abort = 1,
} napi_threadsafe_function_release_mode;

typedef enum {
  napi_tsfn_nonblocking = 0,
  napi_tsfn_blocking = 1,
} napi_threadsafe_function_call_mode;

typedef void (*napi_async_execute_callback)(napi_env env, void* data);
typedef void (*napi_async_complete_callback)(napi_env env, napi_status status, void* data);
typedef void (*napi_threadsafe_function_call_js)(napi_env env, napi_value js_callback, void* context, void* data);
typedef void (*napi_cleanup_hook)(void* arg);
typedef void (*napi_async_cleanup_hook)(napi_async_cleanup_hook_handle handle, void* data);

typedef struct {
  const char* error_message;
  void* engine_reserved;
  uint32_t engine_error_code;
  napi_status error_code;
} napi_extended_error_info;

typedef struct {
  uint32_t major;
  uint32_t minor;
  uint32_t patch;
  const char* release;
} napi_node_version;

typedef napi_value (*napi_callback)(napi_env env, napi_callback_info info);
typedef void (*napi_finalize)(napi_env env, void* finalize_data, void* finalize_hint);

typedef struct {
  const char* utf8name;
  napi_value name;
  napi_callback method;
  napi_callback getter;
  napi_callback setter;
  napi_value value;
  napi_property_attributes attributes;
  void* data;
} napi_property_descriptor;

typedef napi_value (*napi_addon_register_func)(napi_env env, napi_value exports);

typedef struct napi_module {
  int nm_version;
  unsigned int nm_flags;
  const char* nm_filename;
  napi_addon_register_func nm_register_func;
  const char* nm_modname;
  void* nm_priv;
  void* reserved[4];
} napi_module;

#define NAPI_AUTO_LENGTH ((size_t)-1)

#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#define NAPI_EXPORT __declspec(dllexport)
#define NAPI_SYM(ret, name, args) \
  typedef ret (*pfn_##name) args; \
  static inline pfn_##name resolve_##name(void) { \
    static pfn_##name fn = NULL; \
    if (!fn) { \
      fn = (pfn_##name)(void*)GetProcAddress(GetModuleHandleW(NULL), #name); \
    } \
    return fn; \
  }
#define NAPI_CALL(name, ...) (resolve_##name()(__VA_ARGS__))
#else
#define NAPI_EXPORT __attribute__((visibility("default")))
#define NAPI_SYM(ret, name, args) extern ret name args;
#define NAPI_CALL(name, ...) (name(__VA_ARGS__))
#endif

NAPI_SYM(void, napi_module_register, (napi_module* mod))
NAPI_SYM(napi_status, napi_get_version, (napi_env env, uint32_t* result))
NAPI_SYM(napi_status, napi_get_node_version, (napi_env env, const napi_node_version** version))
NAPI_SYM(napi_status, napi_open_handle_scope, (napi_env env, napi_handle_scope* result))
NAPI_SYM(napi_status, napi_close_handle_scope, (napi_env env, napi_handle_scope scope))
NAPI_SYM(napi_status, napi_open_escapable_handle_scope, (napi_env env, napi_escapable_handle_scope* result))
NAPI_SYM(napi_status, napi_close_escapable_handle_scope, (napi_env env, napi_escapable_handle_scope scope))
NAPI_SYM(napi_status, napi_escape_handle, (napi_env env, napi_escapable_handle_scope scope, napi_value escapee, napi_value* result))
NAPI_SYM(napi_status, napi_get_undefined, (napi_env env, napi_value* result))
NAPI_SYM(napi_status, napi_get_null, (napi_env env, napi_value* result))
NAPI_SYM(napi_status, napi_get_global, (napi_env env, napi_value* result))
NAPI_SYM(napi_status, napi_get_boolean, (napi_env env, bool value, napi_value* result))
NAPI_SYM(napi_status, napi_get_value_bool, (napi_env env, napi_value value, bool* result))
NAPI_SYM(napi_status, napi_create_int32, (napi_env env, int32_t value, napi_value* result))
NAPI_SYM(napi_status, napi_create_uint32, (napi_env env, uint32_t value, napi_value* result))
NAPI_SYM(napi_status, napi_create_int64, (napi_env env, int64_t value, napi_value* result))
NAPI_SYM(napi_status, napi_create_double, (napi_env env, double value, napi_value* result))
NAPI_SYM(napi_status, napi_get_value_double, (napi_env env, napi_value value, double* result))
NAPI_SYM(napi_status, napi_get_value_int32, (napi_env env, napi_value value, int32_t* result))
NAPI_SYM(napi_status, napi_get_value_uint32, (napi_env env, napi_value value, uint32_t* result))
NAPI_SYM(napi_status, napi_get_value_int64, (napi_env env, napi_value value, int64_t* result))
NAPI_SYM(napi_status, napi_create_string_utf8, (napi_env env, const char* str, size_t length, napi_value* result))
NAPI_SYM(napi_status, napi_create_string_latin1, (napi_env env, const char* str, size_t length, napi_value* result))
NAPI_SYM(napi_status, napi_create_string_utf16, (napi_env env, const uint16_t* str, size_t length, napi_value* result))
NAPI_SYM(napi_status, napi_get_value_string_utf8, (napi_env env, napi_value value, char* buf, size_t bufsize, size_t* result))
NAPI_SYM(napi_status, napi_get_value_string_latin1, (napi_env env, napi_value value, char* buf, size_t bufsize, size_t* result))
NAPI_SYM(napi_status, napi_get_value_string_utf16, (napi_env env, napi_value value, uint16_t* buf, size_t bufsize, size_t* result))
NAPI_SYM(napi_status, napi_typeof, (napi_env env, napi_value value, napi_valuetype* result))
NAPI_SYM(napi_status, napi_coerce_to_bool, (napi_env env, napi_value value, napi_value* result))
NAPI_SYM(napi_status, napi_coerce_to_number, (napi_env env, napi_value value, napi_value* result))
NAPI_SYM(napi_status, napi_coerce_to_object, (napi_env env, napi_value value, napi_value* result))
NAPI_SYM(napi_status, napi_coerce_to_string, (napi_env env, napi_value value, napi_value* result))
NAPI_SYM(napi_status, napi_strict_equals, (napi_env env, napi_value lhs, napi_value rhs, bool* result))
NAPI_SYM(napi_status, napi_instanceof, (napi_env env, napi_value object, napi_value constructor, bool* result))
NAPI_SYM(napi_status, napi_create_error, (napi_env env, napi_value code, napi_value msg, napi_value* result))
NAPI_SYM(napi_status, napi_create_type_error, (napi_env env, napi_value code, napi_value msg, napi_value* result))
NAPI_SYM(napi_status, napi_create_range_error, (napi_env env, napi_value code, napi_value msg, napi_value* result))
NAPI_SYM(napi_status, node_api_create_syntax_error, (napi_env env, napi_value code, napi_value msg, napi_value* result))
NAPI_SYM(napi_status, napi_throw, (napi_env env, napi_value error))
NAPI_SYM(napi_status, napi_throw_error, (napi_env env, const char* code, const char* msg))
NAPI_SYM(napi_status, napi_throw_type_error, (napi_env env, const char* code, const char* msg))
NAPI_SYM(napi_status, napi_throw_range_error, (napi_env env, const char* code, const char* msg))
NAPI_SYM(napi_status, node_api_throw_syntax_error, (napi_env env, const char* code, const char* msg))
NAPI_SYM(napi_status, napi_is_error, (napi_env env, napi_value value, bool* result))
NAPI_SYM(napi_status, napi_is_exception_pending, (napi_env env, bool* result))
NAPI_SYM(napi_status, napi_get_and_clear_last_exception, (napi_env env, napi_value* result))
NAPI_SYM(napi_status, napi_get_last_error_info, (napi_env env, const napi_extended_error_info** result))
NAPI_SYM(napi_status, napi_create_object, (napi_env env, napi_value* result))
NAPI_SYM(napi_status, napi_set_property, (napi_env env, napi_value object, napi_value key, napi_value value))
NAPI_SYM(napi_status, napi_get_property, (napi_env env, napi_value object, napi_value key, napi_value* result))
NAPI_SYM(napi_status, napi_has_property, (napi_env env, napi_value object, napi_value key, bool* result))
NAPI_SYM(napi_status, napi_delete_property, (napi_env env, napi_value object, napi_value key, bool* result))
NAPI_SYM(napi_status, napi_has_own_property, (napi_env env, napi_value object, napi_value key, bool* result))
NAPI_SYM(napi_status, napi_set_named_property, (napi_env env, napi_value object, const char* utf8name, napi_value value))
NAPI_SYM(napi_status, napi_get_named_property, (napi_env env, napi_value object, const char* utf8name, napi_value* result))
NAPI_SYM(napi_status, napi_has_named_property, (napi_env env, napi_value object, const char* utf8name, bool* result))
NAPI_SYM(napi_status, napi_set_element, (napi_env env, napi_value object, uint32_t index, napi_value value))
NAPI_SYM(napi_status, napi_get_element, (napi_env env, napi_value object, uint32_t index, napi_value* result))
NAPI_SYM(napi_status, napi_has_element, (napi_env env, napi_value object, uint32_t index, bool* result))
NAPI_SYM(napi_status, napi_delete_element, (napi_env env, napi_value object, uint32_t index, bool* result))
NAPI_SYM(napi_status, napi_get_property_names, (napi_env env, napi_value object, napi_value* result))
NAPI_SYM(napi_status, napi_get_all_property_names, (napi_env env, napi_value object, napi_key_collection_mode key_mode, napi_key_filter key_filter, napi_key_conversion key_conversion, napi_value* result))
NAPI_SYM(napi_status, napi_define_properties, (napi_env env, napi_value object, size_t property_count, const napi_property_descriptor* properties))
NAPI_SYM(napi_status, napi_get_prototype, (napi_env env, napi_value object, napi_value* result))
NAPI_SYM(napi_status, napi_object_freeze, (napi_env env, napi_value object))
NAPI_SYM(napi_status, napi_object_seal, (napi_env env, napi_value object))
NAPI_SYM(napi_status, napi_create_function, (napi_env env, const char* utf8name, size_t length, napi_callback cb, void* data, napi_value* result))
NAPI_SYM(napi_status, napi_call_function, (napi_env env, napi_value recv, napi_value func, size_t argc, const napi_value* argv, napi_value* result))
NAPI_SYM(napi_status, napi_get_cb_info, (napi_env env, napi_callback_info cbinfo, size_t* argc, napi_value* argv, napi_value* this_arg, void** data))
NAPI_SYM(napi_status, napi_get_new_target, (napi_env env, napi_callback_info cbinfo, napi_value* result))
NAPI_SYM(napi_status, napi_new_instance, (napi_env env, napi_value constructor, size_t argc, const napi_value* argv, napi_value* result))
NAPI_SYM(napi_status, napi_define_class, (napi_env env, const char* utf8name, size_t length, napi_callback constructor, void* data, size_t property_count, const napi_property_descriptor* properties, napi_value* result))
NAPI_SYM(napi_status, napi_run_script, (napi_env env, napi_value script, napi_value* result))
NAPI_SYM(napi_status, napi_create_array, (napi_env env, napi_value* result))
NAPI_SYM(napi_status, napi_create_array_with_length, (napi_env env, size_t length, napi_value* result))
NAPI_SYM(napi_status, napi_is_array, (napi_env env, napi_value value, bool* result))
NAPI_SYM(napi_status, napi_get_array_length, (napi_env env, napi_value value, uint32_t* result))
NAPI_SYM(napi_status, napi_create_arraybuffer, (napi_env env, size_t byte_length, void** data, napi_value* result))
NAPI_SYM(napi_status, napi_create_external_arraybuffer, (napi_env env, void* external_data, size_t byte_length, napi_finalize finalize_cb, void* finalize_hint, napi_value* result))
NAPI_SYM(napi_status, napi_is_arraybuffer, (napi_env env, napi_value value, bool* result))
NAPI_SYM(napi_status, napi_get_arraybuffer_info, (napi_env env, napi_value arraybuffer, void** data, size_t* byte_length))
NAPI_SYM(napi_status, napi_detach_arraybuffer, (napi_env env, napi_value arraybuffer))
NAPI_SYM(napi_status, napi_is_detached_arraybuffer, (napi_env env, napi_value value, bool* result))
NAPI_SYM(napi_status, napi_create_typedarray, (napi_env env, napi_typedarray_type type, size_t length, napi_value arraybuffer, size_t byte_offset, napi_value* result))
NAPI_SYM(napi_status, napi_is_typedarray, (napi_env env, napi_value value, bool* result))
NAPI_SYM(napi_status, napi_get_typedarray_info, (napi_env env, napi_value typedarray, napi_typedarray_type* type, size_t* length, void** data, napi_value* arraybuffer, size_t* byte_offset))
NAPI_SYM(napi_status, napi_create_dataview, (napi_env env, size_t length, napi_value arraybuffer, size_t byte_offset, napi_value* result))
NAPI_SYM(napi_status, napi_is_dataview, (napi_env env, napi_value value, bool* result))
NAPI_SYM(napi_status, napi_get_dataview_info, (napi_env env, napi_value dataview, size_t* bytelength, void** data, napi_value* arraybuffer, size_t* byte_offset))
NAPI_SYM(napi_status, napi_create_buffer, (napi_env env, size_t length, void** data, napi_value* result))
NAPI_SYM(napi_status, napi_create_buffer_copy, (napi_env env, size_t length, const void* data, void** result_data, napi_value* result))
NAPI_SYM(napi_status, napi_create_external_buffer, (napi_env env, size_t length, void* data, napi_finalize finalize_cb, void* finalize_hint, napi_value* result))
NAPI_SYM(napi_status, napi_is_buffer, (napi_env env, napi_value value, bool* result))
NAPI_SYM(napi_status, napi_get_buffer_info, (napi_env env, napi_value value, void** data, size_t* length))
NAPI_SYM(napi_status, napi_wrap, (napi_env env, napi_value js_object, void* native_object, napi_finalize finalize_cb, void* finalize_hint, napi_ref* result))
NAPI_SYM(napi_status, napi_unwrap, (napi_env env, napi_value js_object, void** result))
NAPI_SYM(napi_status, napi_remove_wrap, (napi_env env, napi_value js_object, void** result))
NAPI_SYM(napi_status, napi_create_reference, (napi_env env, napi_value value, uint32_t initial_refcount, napi_ref* result))
NAPI_SYM(napi_status, napi_delete_reference, (napi_env env, napi_ref ref))
NAPI_SYM(napi_status, napi_reference_ref, (napi_env env, napi_ref ref, uint32_t* result))
NAPI_SYM(napi_status, napi_reference_unref, (napi_env env, napi_ref ref, uint32_t* result))
NAPI_SYM(napi_status, napi_get_reference_value, (napi_env env, napi_ref ref, napi_value* result))
NAPI_SYM(napi_status, napi_create_external, (napi_env env, void* data, napi_finalize finalize_cb, void* finalize_hint, napi_value* result))
NAPI_SYM(napi_status, napi_get_value_external, (napi_env env, napi_value value, void** result))
NAPI_SYM(napi_status, napi_add_finalizer, (napi_env env, napi_value js_object, void* finalize_data, napi_finalize finalize_cb, void* finalize_hint, napi_ref* result))
NAPI_SYM(napi_status, napi_set_instance_data, (napi_env env, void* data, napi_finalize finalize_cb, void* finalize_hint))
NAPI_SYM(napi_status, napi_get_instance_data, (napi_env env, void** data))
NAPI_SYM(napi_status, napi_type_tag_object, (napi_env env, napi_value js_object, const napi_type_tag* type_tag))
NAPI_SYM(napi_status, napi_check_object_type_tag, (napi_env env, napi_value js_object, const napi_type_tag* type_tag, bool* result))
NAPI_SYM(napi_status, napi_create_promise, (napi_env env, napi_deferred* deferred, napi_value* promise))
NAPI_SYM(napi_status, napi_resolve_deferred, (napi_env env, napi_deferred deferred, napi_value resolution))
NAPI_SYM(napi_status, napi_reject_deferred, (napi_env env, napi_deferred deferred, napi_value rejection))
NAPI_SYM(napi_status, napi_is_promise, (napi_env env, napi_value value, bool* is_promise))
NAPI_SYM(napi_status, napi_create_date, (napi_env env, double time, napi_value* result))
NAPI_SYM(napi_status, napi_is_date, (napi_env env, napi_value value, bool* is_date))
NAPI_SYM(napi_status, napi_get_date_value, (napi_env env, napi_value value, double* result))
NAPI_SYM(napi_status, napi_create_symbol, (napi_env env, napi_value description, napi_value* result))
NAPI_SYM(napi_status, napi_create_bigint_int64, (napi_env env, int64_t value, napi_value* result))
NAPI_SYM(napi_status, napi_create_bigint_uint64, (napi_env env, uint64_t value, napi_value* result))
NAPI_SYM(napi_status, napi_create_bigint_words, (napi_env env, int sign_bit, size_t word_count, const uint64_t* words, napi_value* result))
NAPI_SYM(napi_status, napi_get_value_bigint_int64, (napi_env env, napi_value value, int64_t* result, bool* lossless))
NAPI_SYM(napi_status, napi_get_value_bigint_uint64, (napi_env env, napi_value value, uint64_t* result, bool* lossless))
NAPI_SYM(napi_status, napi_get_value_bigint_words, (napi_env env, napi_value value, int* sign_bit, size_t* word_count, uint64_t* words))
NAPI_SYM(napi_status, napi_create_async_work, (napi_env env, napi_value async_resource, napi_value async_resource_name, napi_async_execute_callback execute, napi_async_complete_callback complete, void* data, napi_async_work* result))
NAPI_SYM(napi_status, napi_delete_async_work, (napi_env env, napi_async_work work))
NAPI_SYM(napi_status, napi_queue_async_work, (napi_env env, napi_async_work work))
NAPI_SYM(napi_status, napi_cancel_async_work, (napi_env env, napi_async_work work))
NAPI_SYM(napi_status, napi_async_init, (napi_env env, napi_value async_resource, napi_value async_resource_name, napi_async_context* result))
NAPI_SYM(napi_status, napi_async_destroy, (napi_env env, napi_async_context async_context))
NAPI_SYM(napi_status, napi_make_callback, (napi_env env, napi_async_context async_context, napi_value recv, napi_value func, size_t argc, const napi_value* argv, napi_value* result))
NAPI_SYM(napi_status, napi_open_callback_scope, (napi_env env, napi_value resource_object, napi_async_context context, napi_callback_scope* result))
NAPI_SYM(napi_status, napi_close_callback_scope, (napi_env env, napi_callback_scope scope))
NAPI_SYM(napi_status, napi_create_threadsafe_function, (napi_env env, napi_value func, napi_value async_resource, napi_value async_resource_name, size_t max_queue_size, size_t initial_thread_count, void* thread_finalize_data, napi_finalize thread_finalize_cb, void* context, napi_threadsafe_function_call_js call_js_cb, napi_threadsafe_function* result))
NAPI_SYM(napi_status, napi_get_threadsafe_function_context, (napi_threadsafe_function func, void** result))
NAPI_SYM(napi_status, napi_call_threadsafe_function, (napi_threadsafe_function func, void* data, napi_threadsafe_function_call_mode is_blocking))
NAPI_SYM(napi_status, napi_acquire_threadsafe_function, (napi_threadsafe_function func))
NAPI_SYM(napi_status, napi_release_threadsafe_function, (napi_threadsafe_function func, napi_threadsafe_function_release_mode mode))
NAPI_SYM(napi_status, napi_ref_threadsafe_function, (napi_env env, napi_threadsafe_function func))
NAPI_SYM(napi_status, napi_unref_threadsafe_function, (napi_env env, napi_threadsafe_function func))
NAPI_SYM(napi_status, napi_add_env_cleanup_hook, (napi_env env, napi_cleanup_hook fun, void* arg))
NAPI_SYM(napi_status, napi_remove_env_cleanup_hook, (napi_env env, napi_cleanup_hook fun, void* arg))
NAPI_SYM(napi_status, napi_add_async_cleanup_hook, (napi_env env, napi_async_cleanup_hook hook, void* arg, napi_async_cleanup_hook_handle* remove_handle))
NAPI_SYM(napi_status, napi_remove_async_cleanup_hook, (napi_async_cleanup_hook_handle remove_handle))
NAPI_SYM(napi_status, napi_adjust_external_memory, (napi_env env, int64_t change_in_bytes, int64_t* result))
NAPI_SYM(napi_status, napi_get_uv_event_loop, (napi_env env, void** loop))
NAPI_SYM(napi_status, node_api_symbol_for, (napi_env env, const char* utf8description, size_t length, napi_value* result))
NAPI_SYM(napi_status, node_api_create_property_key_utf8, (napi_env env, const char* str, size_t length, napi_value* result))
NAPI_SYM(napi_status, node_api_create_property_key_latin1, (napi_env env, const char* str, size_t length, napi_value* result))
NAPI_SYM(napi_status, node_api_create_property_key_utf16, (napi_env env, const uint16_t* str, size_t length, napi_value* result))
NAPI_SYM(napi_status, node_api_post_finalizer, (napi_env env, napi_finalize finalize_cb, void* finalize_data, void* finalize_hint))
NAPI_SYM(napi_status, node_api_create_external_string_latin1, (napi_env env, char* str, size_t length, napi_finalize finalize_callback, void* finalize_hint, napi_value* result, bool* copied))
NAPI_SYM(napi_status, node_api_create_external_string_utf16, (napi_env env, uint16_t* str, size_t length, napi_finalize finalize_callback, void* finalize_hint, napi_value* result, bool* copied))
NAPI_SYM(napi_status, node_api_get_module_file_name, (napi_env env, const char** result))
NAPI_SYM(napi_status, node_api_create_buffer_from_arraybuffer, (napi_env env, napi_value arraybuffer, size_t byte_offset, size_t byte_length, napi_value* result))
NAPI_SYM(int, uv_thread_create, (void* tid, void (*entry)(void*), void* arg))
NAPI_SYM(int, uv_thread_join, (void* tid))

#endif
"#;

enum Compiler {
    GnuLike(PathBuf),
    #[cfg(windows)]
    Msvc(PathBuf),
}

impl Compiler {
    fn display(&self) -> std::path::Display<'_> {
        match self {
            Self::GnuLike(p) => p.display(),
            #[cfg(windows)]
            Self::Msvc(p) => p.display(),
        }
    }
}

/// Attempts to compile `c_source` into a native `.node` shared library at `dir/<name>.node`.
/// Returns `None` (with a clear diagnostic) when no C compiler (`clang`, `gcc`, `cc`, or MSVC
/// `cl.exe`) is available in the host environment.
pub fn try_compile_addon(dir: &Path, name: &str, c_source: &str) -> Option<PathBuf> {
    let Some(compiler) = find_compiler() else {
        eprintln!(
            "[skip] no C compiler (clang, gcc, cc, or MSVC cl.exe) found; \
             skipping native addon '{name}'"
        );
        return None;
    };
    std::fs::create_dir_all(dir).expect("create addon build dir");
    let header_path = dir.join("verve_napi_test.h");
    std::fs::write(&header_path, NAPI_TEST_HEADER).expect("write header");
    let src_path = dir.join(format!("{name}.c"));
    std::fs::write(&src_path, c_source).expect("write C source");
    let out_path = dir.join(format!("{name}.node"));

    let mut cmd = match &compiler {
        Compiler::GnuLike(bin) => {
            let mut c = Command::new(bin);
            c.arg("-shared");
            #[cfg(not(windows))]
            c.arg("-fPIC");
            #[cfg(target_os = "macos")]
            c.args(["-undefined", "dynamic_lookup"]);
            c.arg("-I").arg(dir);
            c.arg(&src_path);
            c.arg("-o").arg(&out_path);
            #[cfg(windows)]
            c.arg("-lkernel32");
            c
        }
        #[cfg(windows)]
        Compiler::Msvc(bin) => {
            let obj_path = dir.join(format!("{name}.obj"));
            let mut c = Command::new(bin);
            c.args(["/nologo", "/LD", "/TC"]);
            c.arg(format!("/I{}", dir.display()));
            c.arg(&src_path);
            c.arg(format!("/Fo:{}", obj_path.display()));
            c.arg(format!("/Fe:{}", out_path.display()));
            c.args(["/link", "kernel32.lib"]);
            c
        }
    };

    let output = cmd.output().expect("spawn C compiler");
    assert!(
        output.status.success(),
        "C compiler ({}) failed:\nstdout: {}\nstderr: {}",
        compiler.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Some(out_path)
}

/// Compiles `c_source` into a native `.node` shared library at `dir/<name>.node`.
pub fn compile_addon(dir: &Path, name: &str, c_source: &str) -> PathBuf {
    try_compile_addon(dir, name, c_source)
        .expect("a C compiler (clang, gcc, cc, or MSVC cl.exe) must be available")
}

fn find_compiler() -> Option<Compiler> {
    for name in ["clang", "gcc", "cc"] {
        if Command::new(name).arg("--version").output().is_ok() {
            return Some(Compiler::GnuLike(PathBuf::from(name)));
        }
    }
    #[cfg(windows)]
    if let Some(cl) = find_msvc_cl() {
        return Some(Compiler::Msvc(cl));
    }
    None
}

#[cfg(windows)]
fn find_msvc_cl() -> Option<PathBuf> {
    if Command::new("cl").arg("/?").output().is_ok() {
        return Some(PathBuf::from("cl"));
    }
    if let Ok(vc_tools) = std::env::var("VCToolsInstallDir") {
        let candidate = PathBuf::from(vc_tools)
            .join("bin")
            .join("Hostx64")
            .join("x64")
            .join("cl.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
