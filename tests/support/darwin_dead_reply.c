#include <mach/mach.h>
#include <servers/bootstrap.h>
#include <stdint.h>
#include <string.h>

/* A native sender exits with its reply receive right destroyed, leaving only
 * the queued request and the server's now-dead send-once right. */
#pragma pack(push, 4)
struct envelope {
    mach_msg_header_t header;
    mach_msg_body_t body;
    mach_msg_ool_descriptor_t data;
    mach_msg_port_descriptor_t right;
    uint32_t version;
};
#pragma pack(pop)

int main(int argc, char **argv) {
    if (argc != 3 && argc != 4) return 2;
    mach_port_t service = MACH_PORT_NULL, reply = MACH_PORT_NULL;
    if (bootstrap_look_up(bootstrap_port, argv[1], &service) != KERN_SUCCESS) return 3;
    if (mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &reply) != KERN_SUCCESS) return 4;
    struct envelope message = {0};
    message.header.msgh_bits = MACH_MSGH_BITS_COMPLEX |
        MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE);
    message.header.msgh_size = sizeof(message);
    message.header.msgh_remote_port = service;
    message.header.msgh_local_port = reply;
    message.header.msgh_id = argc == 4 ? -1 : 0x5a594e4b;
    message.body.msgh_descriptor_count = 2;
    message.data.address = argv[2];
    message.data.size = (mach_msg_size_t)strlen(argv[2]);
    message.data.copy = MACH_MSG_VIRTUAL_COPY;
    message.data.type = MACH_MSG_OOL_DESCRIPTOR;
    message.right.disposition = MACH_MSG_TYPE_MOVE_RECEIVE;
    message.right.type = MACH_MSG_PORT_DESCRIPTOR;
    message.version = 1;
    kern_return_t result = mach_msg(&message.header, MACH_SEND_MSG | MACH_SEND_TIMEOUT,
        sizeof(message), 0, MACH_PORT_NULL, 1000, MACH_PORT_NULL);
    mach_port_mod_refs(mach_task_self(), reply, MACH_PORT_RIGHT_RECEIVE, -1);
    mach_port_deallocate(mach_task_self(), service);
    return result == KERN_SUCCESS ? 0 : 5;
}
