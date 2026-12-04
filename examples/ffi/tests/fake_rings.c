#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "../../../crates/node/include/rings.h"

struct ProviderHandle {
  size_t (*signer)(const char *, char *, size_t);
  char *account;
  int connected;
};

static char *copy_string(const char *value) {
  size_t length = strlen(value);
  char *copy = malloc(length + 1);
  if (copy != NULL) {
    memcpy(copy, value, length + 1);
  }
  return copy;
}

static const char *fixture_peer_did(const struct ProviderHandle *provider) {
  return strcmp(provider->account, "fixture-one") == 0 ? "fixture-two"
                                                       : "fixture-one";
}

void rings_node_init_logging(enum LogLevel level) { (void)level; }

void rings_node_listen(const struct ProviderHandle *provider) { (void)provider; }

char *rings_node_request(const struct ProviderHandle *provider,
                         const char *method,
                         const char *params) {
  if (provider == NULL || method == NULL) {
    return NULL;
  }
  char response[512];
  int length;
  if (strcmp(method, "nodeInfo") == 0) {
    length = snprintf(response, sizeof(response), "{\"ok\":true}");
  } else if (strcmp(method, "nodeDid") == 0) {
    length = snprintf(response, sizeof(response), "{\"did\":\"%s\"}",
                      provider->account);
  } else if (strcmp(method, "createOffer") == 0) {
    length = snprintf(response, sizeof(response),
                      "{\"offer\":\"fixture-offer-step0\"}");
  } else if (strcmp(method, "answerOffer") == 0) {
    if (params != NULL && strstr(params, "fixture-offer-step0") != NULL) {
      length = snprintf(response, sizeof(response),
                        "{\"answer\":\"fixture-answer-step1\"}");
    } else {
      ((struct ProviderHandle *)provider)->connected = 1;
      length = snprintf(response, sizeof(response),
                        "{\"answer\":\"fixture-answer-final\"}");
    }
  } else if (strcmp(method, "acceptAnswer") == 0) {
    if (params != NULL && strstr(params, "fixture-answer-step1") != NULL) {
      length = snprintf(response, sizeof(response),
                        "{\"next_offer\":\"fixture-offer-step2\"}");
    } else {
      ((struct ProviderHandle *)provider)->connected = 1;
      length = snprintf(response, sizeof(response), "{}");
    }
  } else if (strcmp(method, "listPeers") == 0) {
    if (provider->connected) {
      length = snprintf(
          response, sizeof(response),
          "{\"peers\":[{\"did\":\"%s\",\"state\":\"Connected\"}]}",
          fixture_peer_did(provider));
    } else {
      length = snprintf(response, sizeof(response), "{\"peers\":[]}");
    }
  } else if (strcmp(method, "sendE2eHandshake") == 0) {
    length = snprintf(response, sizeof(response),
                      "{\"tx_id\":\"fixture-transaction\"}");
  } else if (strcmp(method, "sendE2eMessage") == 0) {
    length = snprintf(response, sizeof(response),
                      "{\"stream_id\":\"fixture-stream\"}");
  } else if (strcmp(method, "takeE2eEvents") == 0) {
    length = snprintf(
        response, sizeof(response),
        "{\"events\":["
        "{\"kind\":\"handshakeRequest\",\"stream_id\":null,\"plaintext\":null},"
        "{\"kind\":\"streamFrame\",\"stream_id\":\"fixture-stream\","
        "\"recipient_public_key\":\"fixture-public-key\","
        "\"plaintext\":\"Zml4dHVyZS1ib2R5\",\"is_final\":true}"
        "]}");
  } else if (strcmp(method, "signerByte") == 0) {
    char signature[96];
    size_t written = provider->signer("rings ffi fixture", signature, sizeof(signature));
    if (written == 0 || written > sizeof(signature)) {
      return NULL;
    }
    length = snprintf(response, sizeof(response), "{\"byte\":%u}",
                      (unsigned char)signature[0]);
  } else {
    return NULL;
  }
  if (length < 0 || (size_t)length >= sizeof(response)) {
    return NULL;
  }
  char *result = malloc((size_t)length + 1);
  if (result == NULL) {
    return NULL;
  }
  memcpy(result, response, (size_t)length + 1);
  return result;
}

void rings_node_string_free(char *value) { free(value); }

void rings_node_provider_destroy(struct ProviderHandle *provider) {
  if (provider == NULL) {
    return;
  }
  free(provider->account);
  free(provider);
}

struct ProviderHandle *rings_node_new_provider_with_callback(
    uint32_t network_id,
    const char *ice_server,
    uint64_t stabilize_interval,
    const char *account,
    const char *account_type,
    const char *storage_path,
    size_t (*signer)(const char *, char *, size_t)) {
  (void)network_id;
  (void)ice_server;
  (void)stabilize_interval;
  (void)account;
  (void)account_type;
  (void)storage_path;
  if (signer == NULL || account == NULL) {
    return NULL;
  }
  struct ProviderHandle *provider = malloc(sizeof(struct ProviderHandle));
  if (provider == NULL) {
    return NULL;
  }
  provider->signer = signer;
  provider->account = copy_string(account);
  provider->connected = 0;
  if (provider->account == NULL) {
    free(provider);
    return NULL;
  }
  char signature[96];
  memset(signature, 0, sizeof(signature));
  size_t written = signer("rings ffi fixture", signature, sizeof(signature));
  if (written == 0 || written > sizeof(signature) ||
      (strcmp(account, "fixture-create-failure") == 0 && signature[0] == 0)) {
    free(provider->account);
    free(provider);
    return NULL;
  }
  return provider;
}

struct ProviderHandle *rings_node_new_provider_with_serialized_config(
    const char *serialized_config,
    const char *storage_path) {
  (void)storage_path;
  if (serialized_config == NULL || storage_path == NULL) {
    return NULL;
  }
  struct ProviderHandle *provider = malloc(sizeof(struct ProviderHandle));
  if (provider == NULL) {
    return NULL;
  }
  provider->signer = NULL;
  provider->account = copy_string("serialized-config");
  provider->connected = 0;
  if (provider->account == NULL) {
    free(provider);
    return NULL;
  }
  return provider;
}
