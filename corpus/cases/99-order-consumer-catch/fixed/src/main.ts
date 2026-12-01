import 'reflect-metadata';
import { NestFactory } from '@nestjs/core';
import { type MicroserviceOptions, Transport } from '@nestjs/microservices';
import { AppModule } from './app.module.js';

const app = await NestFactory.create(AppModule);
app.connectMicroservice<MicroserviceOptions>({
  transport: Transport.KAFKA,
  options: {
    client: { brokers: [process.env.KAFKA_BROKER ?? 'localhost:9092'] },
    consumer: { groupId: 'shipping' },
  },
});
await app.startAllMicroservices();
await app.listen(process.env.PORT ?? 3000);
